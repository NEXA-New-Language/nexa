use crate::semantics::{reachable_types, AnalyzedProgram, SemanticAnalyzer};
use crate::syntax::ast::*;
use crate::types::Type;
use crate::span::Span;
use std::collections::{HashMap, HashSet};

/// Native Apple Silicon (aarch64-apple-darwin) backend: the same AAPCS64
/// code generation as the AArch64 Linux backend, but emitting Mach-O
/// sections with the underscore symbol prefix macOS requires, Mach-O
/// `@PAGE`/`@PAGEOFF` addressing, and calling the macOS libc instead of
/// raw syscalls. Linked with Zig's bundled macOS SDK. Apple reserves x18,
/// so it is never used; the 16-byte stack alignment the Linux backend
/// maintains is also what the Apple ABI requires.
///
/// Register conventions (AAPCS64 + Apple ABI):
/// * Expression results: `x0` for Int/Bool/String/Struct/Array, `d0` for
///   Float. `d1` is the float scratch (right operand). Binary operands
///   are kept in frame temp slots, not in a scratch register.
/// * Arguments: `x0`-`x5` for integers, `d0`-`d5` for floats; further
///   arguments go on the stack at `[x29, #16 + saved*8 + 8*i]`, where
///   `saved` is the number of 8-byte callee-saved registers pushed before
///   the frame pointer is set up (exactly like the x86-64 backend).
/// * Variables: the first four Int/Bool/Struct/Array variables live in
///   the callee-saved `x19`-`x22`; the first four Float variables live in
///   the callee-saved `d8`-`d11` (only their low 64 bits are callee-saved,
///   which is exactly a double). Callee-saved float registers need no
///   spilling around calls, so `spill_float_regs`/`reload_float_regs`
///   are no-ops here. `x9`-`x11` are caller-saved scratch.
/// * Frame pointer `x29`, link register `x30`, stack pointer `sp`.
///   The stack stays 16-byte aligned; callee-saved registers are pushed
///   in pairs with `stp`.
pub struct MacosArmCodeGen {
    label_id: usize,
    string_literals: Vec<(String, String)>,
    float_literals: Vec<(String, u64)>,
    /// Runtime-error location prefixes (`file:line:col: `), interned.
    loc_literals: Vec<(String, String)>,
}

impl Default for MacosArmCodeGen {
    fn default() -> Self {
        Self::new()
    }
}

impl MacosArmCodeGen {
    pub fn new() -> Self {
        Self {
            label_id: 0,
            string_literals: Vec::new(),
            float_literals: Vec::new(),
            loc_literals: Vec::new(),
        }
    }

    /// Compatibility wrapper for callers that only have an untyped AST.
    pub fn generate(self, program: &Program) -> String {
        let mut analyzer = SemanticAnalyzer::new("<codegen>");
        let analyzed = analyzer
            .analyze_program(program)
            .expect("codegen requires a semantically valid program");
        self.generate_analyzed(&analyzed)
    }

    pub fn generate_analyzed(mut self, analyzed: &AnalyzedProgram) -> String {
        if let Some(app) = analyzed
            .program
            .statements
            .iter()
            .find_map(|stmt| match stmt {
                Stmt::UiApp { app, .. } => Some(app),
                _ => None,
            })
        {
            return self.generate_ui_analyzed(analyzed, app);
        }

        let reg_alloc = RegAlloc::new(analyzed);
        let mut ctx = GenCtx {
            analyzed,
            labels: &mut self.label_id,
            strings: &mut self.string_literals,
            floats: &mut self.float_literals,
            locs: &mut self.loc_literals,
            current_file: String::new(),
            frame_size: 0,
            return_label: None,
            loop_stack: Vec::new(),
            reg_alloc: &reg_alloc,
            current_int_regs: Vec::new(),
            current_float_regs: Vec::new(),
        };

        let max_depth = max_expr_depth_program(&analyzed.program);
        let max_stack_args = max_call_stack_args(&analyzed.program);
        let outgoing = max_stack_args.saturating_sub(6);
        let words = analyzed.slot_types.len() + max_depth + 1 + outgoing;
        ctx.frame_size = (words * 8).div_ceil(16) * 16;

        // Registers main's own slots use (actions set their own when
        // generated, so restore main's before each of its statements).
        let main_slots = ctx.slots_in_stmts(&analyzed.program.statements);
        let (main_int_regs, main_float_regs) = ctx.regs_for_slots(&main_slots);
        let mut functions_code = String::new();
        let mut main_body = String::new();
        let mut overload_seen: HashMap<String, usize> = HashMap::new();
        for (i, stmt) in analyzed.program.statements.iter().enumerate() {
            ctx.current_file = analyzed
                .program
                .sources
                .get(i)
                .cloned()
                .unwrap_or_default();
            if let Stmt::Action {
                name, params, body, ..
            } = stmt
            {
                let count = analyzed.actions[&name.name].len();
                let index = *overload_seen.entry(name.name.clone()).or_insert(0);
                overload_seen.insert(name.name.clone(), index + 1);
                ctx.gen_action(name, params, body, index, count, &mut functions_code);
            } else {
                ctx.current_int_regs = main_int_regs.clone();
                ctx.current_float_regs = main_float_regs.clone();
                ctx.gen_stmt(stmt, 0, &mut main_body);
            }
        }
        // The release helpers are standalone functions; clear the
        // current-function registers so no spill is emitted inside them.
        ctx.current_int_regs = Vec::new();
        ctx.current_float_regs = Vec::new();
        ctx.emit_struct_release_helpers(&mut functions_code);
        ctx.emit_array_release_helpers(&mut functions_code);
        ctx.emit_array_append_helpers(&mut functions_code);
        ctx.emit_struct_print_helpers(&mut functions_code);
        ctx.emit_struct_eq_helpers(&mut functions_code);
        ctx.emit_enum_helpers(&mut functions_code);

        let main_saved = GenCtx::saved_count(&main_int_regs, &main_float_regs);
        let mut main_code = String::new();
        main_code.push_str(".globl _main\n_main:\n");
        // Push the callee-saved registers main uses before the frame
        // pointer is set up (so stack arguments keep the
        // `[x29, #16 + saved*8 + 8*i]` layout).
        GenCtx::push_callee_saved(&main_int_regs, &main_float_regs, &mut main_code);
        main_code.push_str("    stp x29, x30, [sp, #-16]!\n    mov x29, sp\n");
        main_code.push_str(&format!("    sub sp, sp, #{}\n", ctx.frame_size));
        ctx.zero_heap_frame_slots(&main_slots, &mut main_code);
        ctx.zero_heap_regs(&main_slots, &mut main_code);
        // argc/argv are still in the argument registers here;
        // hand them to the runtime before any other call.
        main_code.push_str("    bl ___nexa_init_args\n");
        main_code.push_str("    bl ___nexa_init_stack_limit\n");
        main_code.push_str(&main_body);
        // Free the strings main owns (its top-level string locals).
        let main_owned_slots = ctx.owned_slots_in_stmts(&analyzed.program.statements);
        ctx.release_owned_slots(&main_owned_slots, &mut main_code);
        main_code.push_str("    mov w0, #0\n");
        main_code.push_str(&format!("    add sp, sp, #{}\n", ctx.frame_size));
        main_code.push_str("    ldp x29, x30, [sp], #16\n");
        GenCtx::pop_callee_saved(&main_int_regs, &main_float_regs, &mut main_code);
        main_code.push_str("    ret\n");
        let _ = main_saved;

        let mut rodata = String::from(".section __TEXT,__const\n");
        rodata.push_str(".LC_fmt_int:\n    .asciz \"%ld\\n\"\n");
        rodata.push_str(".LC_fmt_float:\n    .asciz \"%.17g\\n\"\n");
        rodata.push_str(".LC_fmt_float_plain:\n    .asciz \"%.17g\"\n");
        rodata.push_str(".LC_fmt_int_plain:\n    .asciz \"%ld\"\n");
        rodata.push_str(".LC_fmt_str:\n    .asciz \"%s\"\n");
        rodata.push_str(".LC_struct_null:\n    .asciz \"null\"\n");
        rodata.push_str(".LC_bool_true:\n    .asciz \"true\"\n");
        rodata.push_str(".LC_bool_false:\n    .asciz \"false\"\n");
        for (label, bits) in &self.float_literals {
            rodata.push_str(&format!("    .balign 8\n{}:\n    .quad {}\n", label, bits));
        }
        for (label, content) in &self.loc_literals {
            rodata.push_str(&format!("{}:\n", label));
            emit_bytes(&mut rodata, content.as_bytes());
            rodata.push_str("    .byte 0\n");
        }
        // String literals live in writable __DATA,__data: their headers carry a
        // reference count (0 = immortal, never freed), and __TEXT,__const is
        // read-only.
        let mut data = String::from(".section __DATA,__data\n");
        for (label, content) in &self.string_literals {
            // Strings carry a 24-byte header (len, cap, refcount) before
            // the NUL-terminated data; the label still points at the data.
            // A literal's refcount is 0: it is immortal, never freed and
            // never appended to in place.
            data.push_str("    .balign 8\n");
            data.push_str(&format!(
                "    .quad {}, {}, 0\n{}:\n",
                content.len(),
                content.len(),
                label
            ));
            emit_bytes(&mut data, content.as_bytes());
            data.push_str("    .byte 0\n");
        }
        GenCtx::emit_enum_data(analyzed, &mut data);

        // Top-level variables live in the global state array (shared
        // with actions), zero-initialized like UI state.
        let state_bytes = analyzed.slot_types.len().max(1) * 8;
        let bss = format!(
            ".section __DATA,__bss\n    .globl ___nexa_ui_state\n    .zerofill __DATA, __bss, ___nexa_ui_state, {}, 3\n",
            state_bytes
        );

        format!(
            "{}\n{}\n.text\n{}{}{}{}\n",
            rodata, data, runtime_asm(), functions_code, main_code, bss
        )
    }

    fn generate_ui_analyzed(mut self, analyzed: &AnalyzedProgram, app: &UiApp) -> String {
        let handlers = collect_ui_handlers(app);
        let handler_indices: HashMap<Span, usize> = handlers
            .iter()
            .enumerate()
            .map(|(i, h)| (h.span, i))
            .collect();
        let foreach_bodies = collect_ui_foreach_bodies(app);
        let foreach_indices: HashMap<Span, usize> = foreach_bodies
            .iter()
            .enumerate()
            .map(|(i, b)| (b.span, i))
            .collect();

        let reg_alloc = RegAlloc::new(analyzed);
        let mut ctx = GenCtx {
            analyzed,
            labels: &mut self.label_id,
            strings: &mut self.string_literals,
            floats: &mut self.float_literals,
            locs: &mut self.loc_literals,
            current_file: String::new(),
            frame_size: 0,
            return_label: None,
            loop_stack: Vec::new(),
            reg_alloc: &reg_alloc,
            current_int_regs: Vec::new(),
            current_float_regs: Vec::new(),
        };

        let max_depth = max_expr_depth_program(&analyzed.program);
        let max_stack_args = max_call_stack_args(&analyzed.program);
        let outgoing = max_stack_args.saturating_sub(6);
        let words = analyzed.slot_types.len() + max_depth + 1 + outgoing;
        ctx.frame_size = (words * 8).div_ceil(16) * 16;

        let mut functions_code = String::new();
        // Top-level actions (including overloads, and helpers reached
        // through an import) are emitted like in a non-UI program, so
        // handlers can call them.
        let mut overload_seen: HashMap<String, usize> = HashMap::new();
        for (i, stmt) in analyzed.program.statements.iter().enumerate() {
            ctx.current_file = analyzed
                .program
                .sources
                .get(i)
                .cloned()
                .unwrap_or_default();
            if let Stmt::Action {
                name, params, body, ..
            } = stmt
            {
                let count = analyzed.actions[&name.name].len();
                let index = *overload_seen.entry(name.name.clone()).or_insert(0);
                overload_seen.insert(name.name.clone(), index + 1);
                ctx.gen_action(name, params, body, index, count, &mut functions_code);
            }
        }
        // Handlers, foreach bodies, the render function and the state
        // initializers all belong to the app statement's file.
        ctx.current_file = analyzed
            .program
            .statements
            .iter()
            .position(|stmt| matches!(stmt, Stmt::UiApp { .. }))
            .and_then(|i| analyzed.program.sources.get(i))
            .cloned()
            .unwrap_or_default();
        for (i, handler) in handlers.iter().enumerate() {
            ctx.gen_ui_handler(handler, i, &mut functions_code);
        }
        for (i, body) in foreach_bodies.iter().enumerate() {
            ctx.gen_ui_foreach_body(
                body,
                i,
                &handler_indices,
                &foreach_indices,
                &mut functions_code,
            );
        }
        // The release helpers are standalone functions; clear the
        // current-function registers so no spill is emitted inside them.
        ctx.current_int_regs = Vec::new();
        ctx.current_float_regs = Vec::new();
        ctx.emit_struct_release_helpers(&mut functions_code);
        ctx.emit_array_release_helpers(&mut functions_code);
        ctx.emit_array_append_helpers(&mut functions_code);
        ctx.emit_struct_print_helpers(&mut functions_code);
        ctx.emit_struct_eq_helpers(&mut functions_code);
        ctx.emit_enum_helpers(&mut functions_code);
        let mut render_code = String::new();
        ctx.gen_ui_render(app, &handler_indices, &foreach_indices, None, &mut render_code);

        // Registers main's own slots use (state slots live in the global
        // array and are never allocated, so this is usually empty).
        let mut main_slots = HashSet::new();
        for state in &app.states {
            ctx.slots_in_expr(&state.value, &mut main_slots);
        }
        let (main_int_regs, main_float_regs) = ctx.regs_for_slots(&main_slots);
        ctx.current_int_regs = main_int_regs.clone();
        ctx.current_float_regs = main_float_regs.clone();
        let mut main_body = String::new();
        for state in &app.states {
            let ty = ctx.gen_expr(&state.value, 0, &mut main_body);
            let slot = ctx.binding(state.name.span);
            // A state initialized from a variable shares the buffer: retain
            // it, and release whatever the state held (null at startup).
            ctx.store_replacing(&state.value, &ty, slot, &mut main_body);
        }
        let app_name_label = ctx.intern_string(&app.name);
        main_body.push_str("    adrp x0, ___nexa_ui_render@PAGE\n    add x0, x0, ___nexa_ui_render@PAGEOFF\n");
        main_body.push_str(&format!(
            "    adrp x1, {}@PAGE\n    add x1, x1, {}@PAGEOFF\n",
            app_name_label, app_name_label
        ));
        main_body.push_str("    bl _nexa_ui_init\n");
        main_body.push_str("    bl _nexa_ui_run\n");

        let main_saved = GenCtx::saved_count(&main_int_regs, &main_float_regs);
        let mut main_code = String::new();
        main_code.push_str(".globl _main\n_main:\n");
        // Push the callee-saved registers main uses before the frame
        // pointer is set up (so stack arguments keep the
        // `[x29, #16 + saved*8 + 8*i]` layout).
        GenCtx::push_callee_saved(&main_int_regs, &main_float_regs, &mut main_code);
        main_code.push_str("    stp x29, x30, [sp, #-16]!\n    mov x29, sp\n");
        main_code.push_str(&format!("    sub sp, sp, #{}\n", ctx.frame_size));
        ctx.zero_heap_frame_slots(&main_slots, &mut main_code);
        ctx.zero_heap_regs(&main_slots, &mut main_code);
        // argc/argv are still in the argument registers here;
        // hand them to the runtime before any other call.
        main_code.push_str("    bl ___nexa_init_args\n");
        main_code.push_str("    bl ___nexa_init_stack_limit\n");
        main_code.push_str(&main_body);
        main_code.push_str("    mov w0, #0\n");
        main_code.push_str(&format!("    add sp, sp, #{}\n", ctx.frame_size));
        main_code.push_str("    ldp x29, x30, [sp], #16\n");
        GenCtx::pop_callee_saved(&main_int_regs, &main_float_regs, &mut main_code);
        main_code.push_str("    ret\n");
        let _ = main_saved;

        let mut rodata = String::from(".section __TEXT,__const\n");
        rodata.push_str(".LC_fmt_int:\n    .asciz \"%ld\\n\"\n");
        rodata.push_str(".LC_fmt_float:\n    .asciz \"%.17g\\n\"\n");
        rodata.push_str(".LC_fmt_float_plain:\n    .asciz \"%.17g\"\n");
        rodata.push_str(".LC_fmt_int_plain:\n    .asciz \"%ld\"\n");
        rodata.push_str(".LC_fmt_str:\n    .asciz \"%s\"\n");
        rodata.push_str(".LC_struct_null:\n    .asciz \"null\"\n");
        rodata.push_str(".LC_bool_true:\n    .asciz \"true\"\n");
        rodata.push_str(".LC_bool_false:\n    .asciz \"false\"\n");
        for (label, bits) in &self.float_literals {
            rodata.push_str(&format!("    .balign 8\n{}:\n    .quad {}\n", label, bits));
        }
        for (label, content) in &self.loc_literals {
            rodata.push_str(&format!("{}:\n", label));
            emit_bytes(&mut rodata, content.as_bytes());
            rodata.push_str("    .byte 0\n");
        }
        // String literals live in writable __DATA,__data: their headers carry a
        // reference count (0 = immortal, never freed), and __TEXT,__const is
        // read-only.
        let mut data = String::from(".section __DATA,__data\n");
        for (label, content) in &self.string_literals {
            // Strings carry a 24-byte header (len, cap, refcount) before
            // the NUL-terminated data; the label still points at the data.
            // A literal's refcount is 0: it is immortal, never freed and
            // never appended to in place.
            data.push_str("    .balign 8\n");
            data.push_str(&format!(
                "    .quad {}, {}, 0\n{}:\n",
                content.len(),
                content.len(),
                label
            ));
            emit_bytes(&mut data, content.as_bytes());
            data.push_str("    .byte 0\n");
        }
        GenCtx::emit_enum_data(analyzed, &mut data);

        // State slots live in the global `___nexa_ui_state` array, zeroed
        // at startup. Mach-O has no `.zero` in a named bss section the
        // way ELF does; `.zerofill` is the Mach-O directive for this.
        let state_bytes = analyzed.slot_types.len().max(1) * 8;
        let bss = format!(
            ".section __DATA,__bss\n    .globl ___nexa_ui_state\n    .zerofill __DATA, __bss, ___nexa_ui_state, {}, 3\n",
            state_bytes
        );

        format!(
            "{}\n{}\n.text\n{}{}{}{}\n{}\n",
            rodata, data, runtime_asm(), functions_code, render_code, main_code, bss
        )
    }

}

/// One compiled event handler: an `on_click` body (no parameter) or an
/// `on_change(value)` body (one String/Bool parameter).
struct UiHandlerInfo<'a> {
    body: &'a Block,
    param: Option<(Ident, Type)>,
    span: Span,
}

fn collect_ui_handlers<'a>(app: &'a UiApp) -> Vec<UiHandlerInfo<'a>> {
    let mut out = Vec::new();
    if let Some(window) = &app.window {
        for item in &window.items {
            collect_ui_item_handlers(item, &mut out);
        }
    }
    out
}

fn collect_ui_item_handlers<'a>(item: &'a UiItem, out: &mut Vec<UiHandlerInfo<'a>>) {
    match item {
        UiItem::Component(comp) => collect_ui_component_handlers(comp, out),
        UiItem::EventHandler(handler) => out.push(UiHandlerInfo {
            body: &handler.body,
            param: None,
            span: handler.span,
        }),
        UiItem::ChangeHandler(handler) => out.push(UiHandlerInfo {
            body: &handler.body,
            param: Some((handler.param.clone(), Type::String)),
            span: handler.span,
        }),
        UiItem::Property(_) => {}
    }
}

fn collect_ui_component_handlers<'a>(comp: &'a UiComponent, out: &mut Vec<UiHandlerInfo<'a>>) {
    match comp {
        UiComponent::Layout { items, .. } => {
            for item in items {
                collect_ui_item_handlers(item, out);
            }
        }
        UiComponent::Button { handler, .. } => {
            if let Some(h) = handler {
                out.push(UiHandlerInfo {
                    body: &h.body,
                    param: None,
                    span: h.span,
                });
            }
        }
        UiComponent::TextField { handler, .. } => {
            if let Some(h) = handler {
                out.push(UiHandlerInfo {
                    body: &h.body,
                    param: Some((h.param.clone(), Type::String)),
                    span: h.span,
                });
            }
        }
        UiComponent::Checkbox { handler, .. } => {
            if let Some(h) = handler {
                out.push(UiHandlerInfo {
                    body: &h.body,
                    param: Some((h.param.clone(), Type::Bool)),
                    span: h.span,
                });
            }
        }
        UiComponent::ForEach { template, .. } => {
            for item in template {
                collect_ui_item_handlers(item, out);
            }
        }
        UiComponent::If {
            then_items,
            else_items,
            ..
        } => {
            for item in then_items.iter().chain(else_items.iter()) {
                collect_ui_item_handlers(item, out);
            }
        }
        _ => {}
    }
}

/// One compiled ForEach template: a `ForEach(item, i in items) { ... }`
/// block, emitted as its own function (like an event handler) and called
/// once per element by the runtime's `nexa_ui_foreach`. `depth` is the
/// snapshot depth the template items print at.
struct UiForeachInfo<'a> {
    items: &'a Expr,
    item: &'a Ident,
    index: &'a Ident,
    template: &'a [UiItem],
    depth: usize,
    span: Span,
}

fn collect_ui_foreach_bodies<'a>(app: &'a UiApp) -> Vec<UiForeachInfo<'a>> {
    let mut out = Vec::new();
    if let Some(window) = &app.window {
        for item in &window.items {
            collect_ui_foreach_item_bodies(item, 1, &mut out);
        }
    }
    out
}

fn collect_ui_foreach_item_bodies<'a>(
    item: &'a UiItem,
    depth: usize,
    out: &mut Vec<UiForeachInfo<'a>>,
) {
    if let UiItem::Component(comp) = item {
        collect_ui_foreach_component_bodies(comp, depth, out);
    }
}

fn collect_ui_foreach_component_bodies<'a>(
    comp: &'a UiComponent,
    depth: usize,
    out: &mut Vec<UiForeachInfo<'a>>,
) {
    match comp {
        UiComponent::Layout { items, .. } => {
            for item in items {
                collect_ui_foreach_item_bodies(item, depth + 1, out);
            }
        }
        UiComponent::ForEach {
            items,
            item,
            index,
            template,
            span,
        } => {
            out.push(UiForeachInfo {
                items,
                item,
                index,
                template,
                depth: depth + 1,
                span: *span,
            });
            for t in template {
                collect_ui_foreach_item_bodies(t, depth + 1, out);
            }
        }
        UiComponent::If {
            then_items,
            else_items,
            ..
        } => {
            for item in then_items.iter().chain(else_items.iter()) {
                collect_ui_foreach_item_bodies(item, depth + 1, out);
            }
        }
        _ => {}
    }
}

struct RegAlloc {
    /// slot -> register name ("x19".."x22" or "d8".."d11").
    map: HashMap<usize, &'static str>,
}

impl RegAlloc {
    fn new(analyzed: &AnalyzedProgram) -> Self {
        const INT_REGS: [&str; 4] = ["x19", "x20", "x21", "x22"];
        const FLOAT_REGS: [&str; 4] = ["d8", "d9", "d10", "d11"];
        let mut map = HashMap::new();
        let mut int_i = 0;
        let mut float_i = 0;
        for (slot, ty) in analyzed.slot_types.iter().enumerate() {
            if analyzed.state_slots.contains(&slot) {
                continue;
            }
            match ty {
                Type::String => {}
                Type::Float => {
                    if float_i < FLOAT_REGS.len() {
                        map.insert(slot, FLOAT_REGS[float_i]);
                        float_i += 1;
                    }
                }
                _ => {
                    if int_i < INT_REGS.len() {
                        map.insert(slot, INT_REGS[int_i]);
                        int_i += 1;
                    }
                }
            }
        }
        RegAlloc { map }
    }

    fn reg(&self, slot: usize) -> Option<&'static str> {
        self.map.get(&slot).copied()
    }
}

struct GenCtx<'a> {
    analyzed: &'a AnalyzedProgram,
    labels: &'a mut usize,
    strings: &'a mut Vec<(String, String)>,
    floats: &'a mut Vec<(String, u64)>,
    locs: &'a mut Vec<(String, String)>,
    /// File of the top-level statement currently being generated (the
    /// module loader records one per statement), for runtime-error
    /// locations. An action body belongs to its declaration's file; a
    /// UI handler/render/state initializer to the app's file.
    current_file: String,
    frame_size: usize,
    /// Label of the epilogue of the function currently being generated
    /// (an action or a UI handler). `return` jumps here; None at the top
    /// level, where `return` is rejected by semantic analysis.
    return_label: Option<String>,
    /// (continue label, break label) of each enclosing loop,
    /// innermost last. `break`/`continue` jump to the top entry;
    /// semantic analysis guarantees one exists.
    loop_stack: Vec<(String, String)>,
    /// Register allocation for this program (slot -> register).
    reg_alloc: &'a RegAlloc,
    /// Callee-saved integer registers this function uses, in push order
    /// (the matching pops run in reverse). Set at function entry.
    current_int_regs: Vec<&'static str>,
    /// Float registers this function uses, as (slot, register) pairs.
    /// They are callee-saved, so they need no spilling around calls.
    /// Set at function entry.
    current_float_regs: Vec<(usize, &'static str)>,
}

impl<'a> GenCtx<'a> {
    fn label(&mut self, prefix: &str) -> String {
        *self.labels += 1;
        format!(".L_{}_{}", prefix, self.labels)
    }

    fn offset(&self, slot: usize) -> usize {
        (slot + 1) * 8
    }

    fn temp_offset(&self, depth: usize) -> usize {
        (self.analyzed.slot_types.len() + depth + 1) * 8
    }

    fn binding(&self, span: Span) -> usize {
        *self.analyzed.bindings.get(&span).expect("analyzed binding")
    }

    fn expr_type(&self, expr: &Expr) -> Type {
        self.analyzed
            .expr_types
            .get(&expr.span())
            .cloned()
            .expect("analyzed expression type")
    }

    /// The native label for an overload. A name with a single overload
    /// keeps the plain label (`___nexa_action_log`); with several overloads
    /// each gets a numeric suffix (`___nexa_action_log_0`, `_1`, ...).
    fn action_label(name: &str, overload_count: usize, overload: usize) -> String {
        if overload_count <= 1 {
            format!("___nexa_action_{}", name)
        } else {
            format!("___nexa_action_{}_{}", name, overload)
        }
    }

    /// The number of 8-byte callee-saved registers a function pushes
    /// (int + float, each padded to an even count so the pushes stay
    /// 16-byte aligned).
    fn saved_count(int_regs: &[&'static str], float_regs: &[(usize, &'static str)]) -> usize {
        let mut n = int_regs.len();
        if n % 2 == 1 {
            n += 1;
        }
        let mut f = float_regs.len();
        if f % 2 == 1 {
            f += 1;
        }
        n + f
    }

    /// Push the callee-saved registers (int then float, each padded to an
    /// even count with a scratch register whose value is preserved by the
    /// matching pop). Must run before the frame pointer is set up.
    fn push_callee_saved(
        int_regs: &[&'static str],
        float_regs: &[(usize, &'static str)],
        out: &mut String,
    ) {
        let mut ints: Vec<&str> = int_regs.to_vec();
        if ints.len() % 2 == 1 {
            ints.push("x9");
        }
        for pair in ints.chunks(2) {
            out.push_str(&format!(
                "    stp {}, {}, [sp, #-16]!\n",
                pair[0], pair[1]
            ));
        }
        let mut floats: Vec<&str> = float_regs.iter().map(|(_, r)| *r).collect();
        if floats.len() % 2 == 1 {
            floats.push("d12");
        }
        for pair in floats.chunks(2) {
            out.push_str(&format!(
                "    stp {}, {}, [sp, #-16]!\n",
                pair[0], pair[1]
            ));
        }
    }

    /// Pop the callee-saved registers, in reverse order of the pushes.
    fn pop_callee_saved(
        int_regs: &[&'static str],
        float_regs: &[(usize, &'static str)],
        out: &mut String,
    ) {
        let mut floats: Vec<&str> = float_regs.iter().map(|(_, r)| *r).collect();
        if floats.len() % 2 == 1 {
            floats.push("d12");
        }
        for pair in floats.chunks(2).rev() {
            out.push_str(&format!(
                "    ldp {}, {}, [sp], #16\n",
                pair[0], pair[1]
            ));
        }
        let mut ints: Vec<&str> = int_regs.to_vec();
        if ints.len() % 2 == 1 {
            ints.push("x9");
        }
        for pair in ints.chunks(2).rev() {
            out.push_str(&format!(
                "    ldp {}, {}, [sp], #16\n",
                pair[0], pair[1]
            ));
        }
    }

    /// Intern the `file:line:col: ` prefix for a trap at `span` in the
    /// file currently being generated, returning its rodata label.
    fn err_loc_label(&mut self, span: Span) -> String {
        let text = super::error_location(&self.current_file, span);
        if let Some((label, _)) = self.locs.iter().find(|(_, c)| *c == text) {
            return label.clone();
        }
        let label = self.label("loc");
        self.locs.push((label.clone(), text));
        label
    }

    /// Emit a call to `___nexa_runtime_error(message, location)` for the
    /// trap at `span`. The helper never returns.
    fn emit_runtime_error(&mut self, out: &mut String, err: &str, span: Span) {
        let loc = self.err_loc_label(span);
        out.push_str(&format!(
            "    adrp x0, {err}@PAGE\n    add x0, x0, {err}@PAGEOFF\n    adrp x1, {loc}@PAGE\n    add x1, x1, {loc}@PAGEOFF\n    bl ___nexa_runtime_error\n"
        ));
    }

    /// After an integer add/sub/neg (`adds`/`subs`/`negs`): trap on
    /// overflow with the location of `span`. The not-overflow branch is
    /// the hot path; the trap sequence falls through and never returns.
    fn emit_overflow_trap(&mut self, out: &mut String, span: Span) {
        let ok = self.label("ovf_ok");
        out.push_str(&format!("    b.vc {ok}\n"));
        self.emit_runtime_error(out, ".Lerr_int_overflow", span);
        out.push_str(&format!("{ok}:\n"));
    }

    /// Load the trap location for `span` into x2, the third argument
    /// register of the runtime helpers that can trap (`___nexa_div`,
    /// `___nexa_concat`, `___nexa_append_array_*`, ...).
    fn load_err_loc(&mut self, out: &mut String, span: Span) {
        let loc = self.err_loc_label(span);
        out.push_str(&format!(
            "    adrp x2, {loc}@PAGE\n    add x2, x2, {loc}@PAGEOFF\n"
        ));
    }

    /// Stack-overflow guard at an action's entry: if this frame
    /// (saved registers + frame + slack for calls made from the
    /// deepest frame) would cross the stack limit `main` recorded
    /// at startup, report a runtime error instead of segfaulting
    /// on a guard page. `__nexa_stack_limit` is 0 when the platform
    /// could not report the stack bounds; the unsigned comparison
    /// then never triggers. Only scratch registers are used, so
    /// argument registers survive.
    fn emit_stack_check(&mut self, saved_words: usize, span: Span, out: &mut String) {
        let needed = self.frame_size + (saved_words + 2) * 8 + 64;
        let ok = self.label("stack_ok");
        emit_mov_imm(out, "x9", needed as i64);
        out.push_str("    sub x9, sp, x9\n");
        out.push_str("    adrp x10, ___nexa_stack_limit@PAGE\n");
        out.push_str("    add x10, x10, ___nexa_stack_limit@PAGEOFF\n");
        out.push_str("    ldr x10, [x10]\n");
        out.push_str("    cmp x9, x10\n");
        out.push_str(&format!("    b.hs {}\n", ok));
        // The location is the action's declaration: the guard runs in
        // the callee, so the call site is not known here.
        self.emit_runtime_error(out, ".Lerr_stack_overflow", span);
        out.push_str(&format!("{}:\n", ok));
    }

    fn gen_action(
        &mut self,
        name: &Ident,
        params: &[Ident],
        body: &Block,
        overload: usize,
        overload_count: usize,
        out: &mut String,
    ) {
        out.push_str(&format!(
            "{}:\n",
            Self::action_label(&name.name, overload_count, overload)
        ));
        // Registers this action's slots use (parameters included, so a
        // parameter stored into a register is preserved for the caller).
        let mut slots = self.slots_in_stmts(&body.statements);
        for param in params {
            slots.insert(self.binding(param.span));
        }
        let (int_regs_used, float_regs_used) = self.regs_for_slots(&slots);
        self.current_int_regs = int_regs_used.clone();
        self.current_float_regs = float_regs_used.clone();
        let saved = Self::saved_count(&int_regs_used, &float_regs_used);
        self.emit_stack_check(saved, name.span, out);
        Self::push_callee_saved(&int_regs_used, &float_regs_used, out);
        out.push_str("    stp x29, x30, [sp, #-16]!\n    mov x29, sp\n");
        out.push_str(&format!("    sub sp, sp, #{}\n", self.frame_size));
        self.zero_heap_frame_slots(&slots, out);
        self.zero_heap_regs(&slots, out);
        let int_regs = ["x0", "x1", "x2", "x3", "x4", "x5"];
        let float_regs = ["d0", "d1", "d2", "d3", "d4", "d5"];
        let sig = &self.analyzed.actions[&name.name][overload];
        let mut int_i = 0;
        let mut float_i = 0;
        let mut stack_i = 0;
        let mut owned_slots = Vec::new();
        for (param, ty) in params.iter().zip(sig.params.iter()) {
            let slot = self.binding(param.span);
            if ty.is_heap() {
                owned_slots.push(slot);
            }
            let off = self.offset(slot);
            match ty {
                Type::Float => {
                    if float_i < 6 {
                        let arg = float_regs[float_i];
                        if let Some(reg) = self.slot_reg(slot) {
                            out.push_str(&format!("    fmov {}, {}\n", reg, arg));
                        } else {
                            out.push_str(&format!("    str {}, [x29, #{}]\n", arg, -(off as i64)));
                        }
                        float_i += 1;
                    } else {
                        // Stack argument i lives at [x29, #16 + 8*N + 8*i],
                        // where N is the callee-saved registers pushed
                        // before the frame pointer was set up.
                        let arg_off = 16 + saved * 8 + stack_i * 8;
                        out.push_str(&format!("    ldr d0, [x29, #{}]\n", arg_off));
                        if let Some(reg) = self.slot_reg(slot) {
                            out.push_str(&format!("    fmov {}, d0\n", reg));
                        } else {
                            out.push_str(&format!("    str d0, [x29, #{}]\n", -(off as i64)));
                        }
                        stack_i += 1;
                    }
                }
                _ => {
                    if int_i < 6 {
                        let arg = int_regs[int_i];
                        if let Some(reg) = self.slot_reg(slot) {
                            out.push_str(&format!("    mov {}, {}\n", reg, arg));
                        } else {
                            out.push_str(&format!("    str {}, [x29, #{}]\n", arg, -(off as i64)));
                        }
                        int_i += 1;
                    } else {
                        let arg_off = 16 + saved * 8 + stack_i * 8;
                        out.push_str(&format!("    ldr x0, [x29, #{}]\n", arg_off));
                        if let Some(reg) = self.slot_reg(slot) {
                            out.push_str(&format!("    mov {}, x0\n", reg));
                        } else {
                            out.push_str(&format!("    str x0, [x29, #{}]\n", -(off as i64)));
                        }
                        stack_i += 1;
                    }
                }
            }
        }
        let ret_label = format!("{}_ret", Self::action_label(&name.name, overload_count, overload));
        self.return_label = Some(ret_label.clone());
        for stmt in &body.statements {
            self.gen_stmt(stmt, 0, out);
        }
        // The return label: a `return` jumps here with the value in x0
        // (or d0 for Float). Preserve it across the release below, whose
        // helper calls clobber x0 (the save is 16 bytes, so the stack
        // stays aligned). A returned heap value borrowed from a slot was
        // retained by the `return` statement, so the slot's release leaves
        // the caller's reference alive. Falling off the end is unreachable
        // for actions with a return type (semantic analysis requires every
        // path to return), and void callers ignore x0.
        out.push_str(&format!("{}:\n", ret_label));
        out.push_str("    sub sp, sp, #16\n    str x0, [sp]\n    str d0, [sp, #8]\n");
        // Free the heap values this action owns: its string/struct/array
        // parameters and its string/struct/array locals. The caller keeps its
        // own references (a heap argument copied from a variable or a
        // field was retained at the call site).
        owned_slots.extend(self.owned_slots_in_stmts(&body.statements));
        self.release_owned_slots(&owned_slots, out);
        out.push_str("    ldr x0, [sp]\n    ldr d0, [sp, #8]\n    add sp, sp, #16\n");
        out.push_str(&format!("    add sp, sp, #{}\n", self.frame_size));
        out.push_str("    ldp x29, x30, [sp], #16\n");
        Self::pop_callee_saved(&int_regs_used, &float_regs_used, out);
        out.push_str("    ret\n");
        self.return_label = None;
        self.current_int_regs = Vec::new();
        self.current_float_regs = Vec::new();
    }

    fn is_state_slot(&self, slot: usize) -> bool {
        self.analyzed.state_slots.contains(&slot)
    }

    /// Store x0/d0 into a binding: a register-allocated slot takes
    /// a register move, `state` variables live in the global
    /// `___nexa_ui_state` array, ordinary locals live in the stack frame.
    fn store_slot(&self, out: &mut String, ty: &Type, slot: usize) {
        if let Some(reg) = self.slot_reg(slot) {
            if *ty == Type::Float {
                out.push_str(&format!("    fmov {}, d0\n", reg));
            } else {
                out.push_str(&format!("    mov {}, x0\n", reg));
            }
            return;
        }
        if self.is_state_slot(slot) {
            out.push_str("    adrp x9, ___nexa_ui_state@PAGE\n    add x9, x9, ___nexa_ui_state@PAGEOFF\n");
            if *ty == Type::Float {
                out.push_str(&format!("    str d0, [x9, #{}]\n", slot * 8));
            } else {
                out.push_str(&format!("    str x0, [x9, #{}]\n", slot * 8));
            }
        } else {
            store_x0(out, ty, self.offset(slot));
        }
    }

    /// Label fragment for a type, used to name per-element array release
    /// helpers (`___nexa_release_array_<Elem>`).
    fn type_mangle(ty: &Type) -> String {
        match ty {
            Type::Int => "Int".to_string(),
            Type::Float => "Float".to_string(),
            Type::String => "String".to_string(),
            Type::Bool => "Bool".to_string(),
            Type::Void => "Void".to_string(),
            Type::Struct(name) => format!("Struct_{}", name),
            Type::Enum(name, args) => {
                let mut m = format!("Enum_{}_{}", name, args.len());
                for arg in args {
                    m.push('_');
                    m.push_str(&Self::type_mangle(arg));
                }
                m
            }
            Type::Array(elem) => format!("Array_{}", Self::type_mangle(elem)),
            Type::Function { .. } => "Function".to_string(),
            Type::Unknown(_) => unreachable!("unresolved inference variable in codegen"),
            Type::Param(_) => unreachable!("unsubstituted type parameter in codegen"),
        }
    }

    /// The release function for a heap value type (`___nexa_release` for a
    /// string, `___nexa_release_<Name>` for a struct,
    /// `___nexa_release_array_<Elem>` for an array), or None for a value
    /// type that needs no release.
    fn release_label(ty: &Type) -> Option<String> {
        match ty {
            Type::String => Some("___nexa_release".to_string()),
            Type::Struct(name) => Some(format!("___nexa_release_{}", name)),
            Type::Enum(name, args) => {
                let mut label = format!("___nexa_release_enum_{}_{}", name, args.len());
                for arg in args {
                    label.push('_');
                    label.push_str(&Self::type_mangle(arg));
                }
                Some(label)
            }
            Type::Array(elem) => Some(format!(
                "___nexa_release_array_{}",
                Self::type_mangle(elem)
            )),
            _ => None,
        }
    }

    /// Emit the release of the heap value whose pointer is in x0. A
    /// no-op for value types. (Float registers are callee-saved here,
    /// so no spilling is needed around the call.)
    fn emit_release_x0(&self, ty: &Type, out: &mut String) {
        if let Some(label) = Self::release_label(ty) {
            out.push_str(&format!("    bl {}\n", label));
        }
    }

    /// After storing a heap value, retain it when the value was borrowed
    /// from somewhere else (a variable or a field): the buffer now has two
    /// owners. A fresh allocation (a concatenation, a struct literal, an
    /// array literal) is already owned, and a literal is immortal, so
    /// neither is retained. `x0` still holds the pointer after `store_slot`.
    fn retain_heap_copy(&self, value: &Expr, ty: &Type, out: &mut String) {
        if ty.is_heap()
            && self.owned_heap_type(value).is_none()
        {
            out.push_str("    bl ___nexa_retain\n");
        }
    }

    /// Store the value in `x0` into a slot, releasing the heap value the
    /// slot held (if any). A borrowed heap value is retained first, so
    /// `s = s` and aliasing stay correct, and the release never frees the
    /// value being stored. Heap frame slots are zero-initialized at function
    /// entry, and the global state array starts zeroed, so the first store
    /// releases a null pointer (a no-op).
    fn store_replacing(&self, value: &Expr, ty: &Type, slot: usize, out: &mut String) {
        if !ty.is_heap() {
            self.store_slot(out, ty, slot);
            return;
        }
        // Save x0 on the stack (16 bytes, keeps alignment), retain the
        // incoming value if it is borrowed, then release the old slot
        // value and store the new one.
        out.push_str("    str x0, [sp, #-16]!\n");
        if self.owned_heap_type(value).is_none() {
            out.push_str("    ldr x0, [sp]\n    bl ___nexa_retain\n");
        }
        self.load_ptr_slot(slot, out);
        self.emit_release_x0(ty, out);
        out.push_str("    ldr x0, [sp], #16\n");
        self.store_slot(out, ty, slot);
    }

    /// Store the value in x0/d0 into a slot, always retaining a
    /// heap value first and releasing the slot's old heap value.
    /// Used for match payload bindings, whose value is borrowed
    /// from the target block.
    fn store_replacing_raw(&self, ty: &Type, slot: usize, out: &mut String) {
        if !ty.is_heap() {
            self.store_slot(out, ty, slot);
            return;
        }
        out.push_str("    str x0, [sp, #-16]!\n");
        out.push_str("    ldr x0, [sp]\n    bl ___nexa_retain\n");
        self.load_ptr_slot(slot, out);
        self.emit_release_x0(ty, out);
        out.push_str("    ldr x0, [sp], #16\n");
        self.store_slot(out, ty, slot);
    }

    /// Whether evaluating `expr` produces a fresh heap string the caller
    /// owns (a concatenation). Literals are immortal, variables are
    /// borrowed, and a wholly constant concatenation is folded to a
    /// literal — only a real `+` on strings allocates.
    fn expr_owns_string(&self, expr: &Expr) -> bool {
        if const_eval(expr).is_some() {
            return false;
        }
        (matches!(expr, Expr::Binary { op: BinaryOp::Add, .. })
            && self.expr_type(expr) == Type::String)
            || matches!(expr, Expr::Call { callee, .. } if callee.name == "load_text" || callee.name == "today" || callee.name == "format_datetime" || callee.name == "json_escape" || callee.name == "json_get_string" || callee.name == "http_get" || callee.name == "http_post" || callee.name == "http_get_headers" || callee.name == "http_post_headers" || callee.name == "substring" || callee.name == "char_at" || callee.name == "to_string")
    }

    /// The fresh heap value evaluating `expr` produces, if it is one the
    /// caller owns: a string concatenation, a struct literal (which
    /// always allocates), an array literal (which always allocates), or
    /// a field/element loaded out of a fresh container (a struct/array
    /// literal). The last case is owned because the container is
    /// released right after the load, so the load arms retain the value
    /// first and the caller releases it. Anything else is borrowed (a
    /// variable, a field, an element) or immortal (a literal).
    fn owned_heap_type(&self, expr: &Expr) -> Option<Type> {
        if self.expr_owns_string(expr) {
            Some(Type::String)
        } else if let Expr::StructLit { name, .. } = expr {
            Some(Type::Struct(name.name.clone()))
        } else if let Expr::EnumLit { enum_name, variant, .. } = expr {
            // A payload-carrying construction allocates (owned); a
            // payload-less variant is an immortal singleton
            // (borrowed).
            let has_payload = self
                .analyzed
                .enums
                .get(&enum_name.name)
                .and_then(|def| def.payload_of(&variant.name))
                .is_some_and(|payload| !payload.is_empty());
            if has_payload {
                Some(self.expr_type(expr))
            } else {
                None
            }
        } else if matches!(expr, Expr::Array { .. })
            || matches!(expr, Expr::Call { callee, .. } if callee.name == "split" || callee.name == "args")
            || matches!(expr, Expr::Call { callee, .. }
                if self.analyzed.actions.contains_key(&callee.name)
                    && self.expr_type(expr).is_heap())
        {
            // A user action returning a heap value transfers one owned
            // reference to the caller (the callee retains the value it
            // returns before its exit releases run).
            Some(self.expr_type(expr))
        } else if let Expr::Field { base, .. } | Expr::Index { base, .. } = expr {
            if self.owned_heap_type(base).is_some() {
                let ty = self.expr_type(expr);
                if ty.is_heap() {
                    return Some(ty);
                }
            }
            None
        } else {
            None
        }
    }

    /// (field index, field type) for a field of a struct type.
    fn field_info(&self, ty: &Type, field: &str) -> (usize, Type) {
        match ty {
            Type::Struct(name) => {
                let def = &self.analyzed.structs[name];
                def.fields
                    .iter()
                    .position(|(n, _)| n == field)
                    .map(|i| (i, def.fields[i].1.clone()))
                    .expect("the analyzer checked the field exists")
            }
            _ => panic!("field access on a non-struct type"),
        }
    }

    /// Heap-typed frame slots declared in these statements (strings,
    /// structs and arrays, including nested blocks). UI `state`
    /// declarations never appear in these statements, so state is
    /// never released here; a top-level (global) variable declared in
    /// `main`'s statements is released at main's exit.
    fn owned_slots_in_stmts(&self, stmts: &[Stmt]) -> Vec<usize> {
        let mut slots = Vec::new();
        for stmt in stmts {
            match stmt {
                Stmt::Let { name, .. } | Stmt::Var { name, .. } | Stmt::Const { name, .. } => {
                    let slot = self.binding(name.span);
                    if self
                        .analyzed
                        .slot_types
                        .get(slot)
                        .is_some_and(|ty| ty.is_heap())
                    {
                        slots.push(slot);
                    }
                }
                Stmt::If {
                    then_branch,
                    else_branch,
                    ..
                } => {
                    slots.extend(self.owned_slots_in_stmts(&then_branch.statements));
                    if let Some(eb) = else_branch {
                        slots.extend(self.owned_slots_in_stmts(&eb.statements));
                    }
                }
                Stmt::While { body, .. } | Stmt::Repeat { body, .. } => {
                    slots.extend(self.owned_slots_in_stmts(&body.statements));
                }
                Stmt::For {
                    item, body, span, ..
                } => {
                    // The retained array and the current element are
                    // released at function exit, like heap locals;
                    // each iteration's store already released the
                    // previous element.
                    slots.push(self.analyzed.for_loops[span].array);
                    let item_slot = self.binding(item.span);
                    if self
                        .analyzed
                        .slot_types
                        .get(item_slot)
                        .is_some_and(|ty| ty.is_heap())
                    {
                        slots.push(item_slot);
                    }
                    slots.extend(self.owned_slots_in_stmts(&body.statements));
                }
                Stmt::Match { arms, .. } => {
                    for arm in arms {
                        if let Pattern::Variant { bindings, .. } = &arm.pattern {
                            for binding in bindings {
                                if binding.name != "_" {
                                    let slot = self.binding(binding.span);
                                    if self
                                        .analyzed
                                        .slot_types
                                        .get(slot)
                                        .is_some_and(|ty| ty.is_heap())
                                    {
                                        slots.push(slot);
                                    }
                                }
                            }
                        }
                        slots.extend(self.owned_slots_in_stmts(&arm.body.statements));
                    }
                }
                _ => {}
            }
        }
        slots
    }

    /// Release every heap value in `slots` (function exit). Each slot holds
    /// a pointer the function owns; the release function depends on the
    /// slot's type.
    fn release_owned_slots(&self, slots: &[usize], out: &mut String) {
        for slot in slots {
            let ty = self.analyzed.slot_types.get(*slot).cloned();
            if let Some(ty) = ty {
                self.load_ptr_slot(*slot, out);
                self.emit_release_x0(&ty, out);
            }
        }
    }

    /// Emit one release helper per struct type. `___nexa_release_<Name>`
    /// decrements the refcount at [ptr - 8] and, when it reaches 0,
    /// releases each string/struct field and frees the block. A struct
    /// value is a pointer to its first field, so field `i` is at
    /// [ptr + 8*i] and the block starts at [ptr - 8].
    fn emit_struct_release_helpers(&self, out: &mut String) {
        let mut names: Vec<&String> = self.analyzed.structs.keys().collect();
        names.sort();
        for name in names {
            let def = &self.analyzed.structs[name];
            out.push_str(&format!(
                ".globl ___nexa_release_{}\n___nexa_release_{}:\n",
                name, name
            ));
            out.push_str(&format!("    cbz x0, .Lrel_{}_done\n", name));
            // The helper uses x19 to hold the struct pointer and x20
            // the last heap field across the field releases; save
            // them (and the link register) first.
            out.push_str("    stp x29, x30, [sp, #-16]!\n    mov x29, sp\n");
            out.push_str("    stp x19, x20, [sp, #-16]!\n");
            out.push_str("    mov x19, x0\n");
            out.push_str("    ldr x9, [x19, #-8]\n");
            out.push_str(&format!("    cbz x9, .Lrel_{}_done_pop\n", name));
            out.push_str("    sub x9, x9, #1\n");
            out.push_str("    str x9, [x19, #-8]\n");
            out.push_str(&format!("    cbnz x9, .Lrel_{}_done_pop\n", name));
            let heap_fields: Vec<(usize, String)> = def
                .fields
                .iter()
                .enumerate()
                .filter_map(|(i, (_, ty))| Self::release_label(ty).map(|l| (i, l)))
                .collect();
            if heap_fields.is_empty() {
                out.push_str("    sub x0, x19, #8\n    bl _free\n");
            } else {
                self.emit_helper_stack_check(out);
                let (last_i, last_label) = heap_fields.last().unwrap().clone();
                for (i, label) in &heap_fields[..heap_fields.len() - 1] {
                    out.push_str(&format!(
                        "    ldr x0, [x19, #{}]\n    bl {}\n",
                        8 * i,
                        label
                    ));
                }
                // Free this block, then tail-jump to the last heap
                // field's release: a chain of structs linked through
                // their last heap field releases in constant stack.
                out.push_str(&format!("    ldr x20, [x19, #{}]\n", 8 * last_i));
                out.push_str("    sub x0, x19, #8\n    bl _free\n");
                out.push_str("    mov x0, x20\n");
                out.push_str("    ldp x19, x20, [sp], #16\n");
                out.push_str("    ldp x29, x30, [sp], #16\n");
                out.push_str(&format!("    b {}\n", last_label));
            }
            out.push_str(&format!(".Lrel_{}_done_pop:\n", name));
            out.push_str("    ldp x19, x20, [sp], #16\n");
            out.push_str("    ldp x29, x30, [sp], #16\n");
            out.push_str(&format!(".Lrel_{}_done:\n    ret\n", name));
        }
    }

    /// Collect the array element types used in the program, from every
    /// analyzed expression type, slot type and action signature, closed
    /// under nesting (an `Array(Array(Int))` also needs the `Array(Int)`
    /// helpers), sorted by mangled name. Shared by the per-element
    /// release and append helpers.
    fn collect_array_elem_types(&self) -> Vec<Type> {
        let mut elems: Vec<Type> = Vec::new();
        for ty in reachable_types(&self.analyzed) {
            if let Type::Array(elem) = ty {
                elems.push(*elem);
            }
        }
        elems.sort_by_key(|ty| Self::type_mangle(ty));
        elems.dedup_by_key(|ty| Self::type_mangle(ty));
        elems
    }

    /// Every enum instantiation reachable in the program, sorted by
    /// mangled name. Helpers and singletons are emitted per
    /// instantiation.
    fn enum_instantiations(&self) -> Vec<Type> {
        let mut tys: Vec<Type> = reachable_types(&self.analyzed)
            .into_iter()
            .filter(|ty| matches!(ty, Type::Enum(_, _)))
            .collect();
        tys.sort_by_key(|ty| Self::type_mangle(ty));
        tys.dedup_by_key(|ty| Self::type_mangle(ty));
        tys
    }

    /// Print helper label for an enum instantiation. The
    /// non-generic form keeps the slice-1 name.
    fn enum_print_label(ty: &Type) -> String {
        match ty {
            Type::Enum(name, args) if args.is_empty() => {
                format!("___nexa_print_enum_{}", name)
            }
            Type::Enum(name, args) => {
                let mut label = format!("___nexa_print_enum_{}_{}", name, args.len());
                for arg in args {
                    label.push('_');
                    label.push_str(&Self::type_mangle(arg));
                }
                label
            }
            _ => unreachable!("enum print label for a non-enum type"),
        }
    }

    /// Equality helper label for an enum instantiation.
    fn enum_eq_label(ty: &Type) -> String {
        match ty {
            Type::Enum(name, args) => {
                let mut label = format!("___nexa_enum_eq_{}_{}", name, args.len());
                for arg in args {
                    label.push('_');
                    label.push_str(&Self::type_mangle(arg));
                }
                label
            }
            _ => unreachable!("enum eq label for a non-enum type"),
        }
    }

    /// Guard against unbounded helper recursion (deep enum/struct
    /// print, equality and release chains): if `sp - 256` would
    /// cross the stack limit recorded at startup, report a runtime
    /// error instead of segfaulting. Clobbers x9/x10 only; a zero
    /// limit (unknown bounds) never triggers.
    fn emit_helper_stack_check(&self, out: &mut String) {
        out.push_str(
            "    sub x9, sp, #256\n    adrp x10, ___nexa_stack_limit@PAGE\n    add x10, x10, ___nexa_stack_limit@PAGEOFF\n    ldr x10, [x10]\n    cmp x9, x10\n    b.hs 1f\n    adrp x0, .Lerr_stack_overflow@PAGE\n    add x0, x0, .Lerr_stack_overflow@PAGEOFF\n    mov x1, #36\n    bl ___nexa_runtime_error\n1:\n",
        );
    }

    /// Emit one element-aware release helper per array element type used
    /// in the program. `___nexa_release_array_<Elem>` decrements the
    /// refcount at [ptr - 8] and, when it reaches 0, releases each heap
    /// element and frees the 24-byte header plus the data. Plain
    /// `___nexa_release` would free the block but leak heap elements.
    /// x19 holds the data pointer, x20 the length and x21 the index
    /// across the element releases; every stack adjustment is a multiple
    /// of 16, so SP stays 16-byte aligned at every call.
    fn emit_array_release_helpers(&self, out: &mut String) {
        for elem in self.collect_array_elem_types() {
            let name = Self::type_mangle(&elem);
            out.push_str(&format!(
                ".globl ___nexa_release_array_{}\n___nexa_release_array_{}:\n",
                name, name
            ));
            out.push_str(&format!("    cbz x0, .Lrelarr_{}_done\n", name));
            // The helper uses x19-x21 to hold the pointer, length and
            // index across the element releases; save them (and the link
            // register) first.
            out.push_str("    stp x29, x30, [sp, #-16]!\n    mov x29, sp\n");
            out.push_str("    stp x19, x20, [sp, #-16]!\n    str x21, [sp, #-16]!\n");
            out.push_str("    mov x19, x0\n");
            out.push_str("    ldr x9, [x19, #-8]\n");
            out.push_str(&format!("    cbz x9, .Lrelarr_{}_done_pop\n", name));
            out.push_str("    sub x9, x9, #1\n");
            out.push_str("    str x9, [x19, #-8]\n");
            out.push_str(&format!("    cbnz x9, .Lrelarr_{}_done_pop\n", name));
            if let Some(label) = Self::release_label(&elem) {
                // A one-element array frees its block and tail-jumps
                // to the element release, so a chain of
                // single-element arrays (or an enum payload holding
                // one) releases in constant stack.
                out.push_str("    ldr x20, [x19, #-24]\n");
                out.push_str("    cmp x20, #1\n");
                out.push_str(&format!("    b.ne .Lrelarr_{}_many\n", name));
                out.push_str("    ldr x20, [x19]\n");
                out.push_str("    sub x0, x19, #24\n    bl _free\n");
                out.push_str("    mov x0, x20\n");
                out.push_str("    ldr x21, [sp], #16\n    ldp x19, x20, [sp], #16\n");
                out.push_str("    ldp x29, x30, [sp], #16\n");
                out.push_str(&format!("    b {}\n", label));
                out.push_str(&format!(".Lrelarr_{}_many:\n", name));
                // Heap elements: release each one, then free the block.
                out.push_str("    mov x21, xzr\n");
                out.push_str(&format!(".Lrelarr_{}_loop:\n", name));
                out.push_str("    cmp x21, x20\n");
                out.push_str(&format!("    b.hs .Lrelarr_{}_free\n", name));
                out.push_str("    ldr x0, [x19, x21, lsl #3]\n");
                out.push_str(&format!("    bl {}\n", label));
                out.push_str("    add x21, x21, #1\n");
                out.push_str(&format!("    b .Lrelarr_{}_loop\n", name));
                out.push_str(&format!(".Lrelarr_{}_free:\n", name));
                out.push_str("    sub x0, x19, #24\n    bl _free\n");
            } else {
                // Value elements need no per-element release.
                out.push_str("    sub x0, x19, #24\n    bl _free\n");
            }
            out.push_str(&format!(".Lrelarr_{}_done_pop:\n", name));
            out.push_str("    ldr x21, [sp], #16\n    ldp x19, x20, [sp], #16\n");
            out.push_str("    ldp x29, x30, [sp], #16\n");
            out.push_str(&format!(".Lrelarr_{}_done:\n    ret\n", name));
        }
    }

    /// Emit one append helper per array element type used in the
    /// program. `___nexa_append_array_<Elem>(array, value)` returns the
    /// (possibly new) array data pointer. The value is passed by its
    /// 8 bytes in x1 (a Float's bits), so the helper is the same shape
    /// for every element type; only the shared-reallocation path
    /// differs, because it must retain each copied heap element. The
    /// caller retained a borrowed heap value before the call, so the
    /// helper never retains or releases the value itself.
    ///
    /// In place when the array is uniquely owned (refcount 1) with
    /// room; otherwise a new block (double capacity, minimum 16). A
    /// shared array is never mutated in place: the old block keeps its
    /// elements, so each copied heap element is retained once (the new
    /// block is an additional owner). A unique array's old block is
    /// freed without releasing its elements (they moved to the new
    /// block). Overflow and out-of-memory trap via
    /// `___nexa_runtime_error`. x19 holds the array pointer, x20 the
    /// value, x21 the length, x22 the capacity (then the retain-loop
    /// index), x23 the new block and x24 the new capacity across the
    /// malloc/memcpy/free/retain calls; every stack adjustment is a
    /// multiple of 16, so SP stays 16-byte aligned at every call.
    /// `___nexa_retain` clobbers only x9 (and preserves x0), so the
    /// retain loop keeps nothing live in x9 across it.
    fn emit_array_append_helpers(&self, out: &mut String) {
        for elem in self.collect_array_elem_types() {
            let name = Self::type_mangle(&elem);
            out.push_str(&format!(
                ".globl ___nexa_append_array_{}\n___nexa_append_array_{}:\n",
                name, name
            ));
            out.push_str("    stp x29, x30, [sp, #-16]!\n    mov x29, sp\n");
            out.push_str("    stp x19, x20, [sp, #-16]!\n");
            out.push_str("    stp x21, x22, [sp, #-16]!\n");
            out.push_str("    stp x23, x24, [sp, #-16]!\n");
            out.push_str("    stp x25, x26, [sp, #-16]!\n");
            out.push_str("    mov x19, x0\n");
            out.push_str("    mov x20, x1\n");
            out.push_str("    mov x25, x2\n");
            out.push_str("    ldr x21, [x19, #-24]\n");
            out.push_str("    ldr x22, [x19, #-16]\n");
            out.push_str("    ldr x9, [x19, #-8]\n");
            out.push_str("    cmp x9, #1\n");
            out.push_str(&format!("    b.ne .Lappend_{}_grow\n", name));
            out.push_str("    cmp x21, x22\n");
            out.push_str(&format!("    b.hs .Lappend_{}_grow\n", name));
            out.push_str("    str x20, [x19, x21, lsl #3]\n");
            out.push_str("    add x21, x21, #1\n");
            out.push_str("    str x21, [x19, #-24]\n");
            out.push_str("    mov x0, x19\n");
            out.push_str(&format!("    b .Lappend_{}_done\n", name));
            out.push_str(&format!(".Lappend_{}_grow:\n", name));
            // newcap = cap * 2 (a capacity is non-negative, so the
            // doubling wraps exactly when the result is smaller).
            out.push_str("    lsl x24, x22, #1\n");
            out.push_str("    cmp x24, x22\n");
            out.push_str(&format!("    b.lo .Lappend_{}_overflow\n", name));
            out.push_str("    cmp x24, #16\n");
            out.push_str(&format!("    b.hs .Lappend_{}_cap_ok\n", name));
            out.push_str("    mov x24, #16\n");
            out.push_str(&format!(".Lappend_{}_cap_ok:\n", name));
            // bytes = newcap * 8 + 24: newcap * 8 overflows exactly
            // when newcap >= 2^61; the +24 then traps on carry.
            out.push_str("    movz x9, #0x2000, lsl #48\n");
            out.push_str("    cmp x24, x9\n");
            out.push_str(&format!("    b.hs .Lappend_{}_overflow\n", name));
            out.push_str("    lsl x9, x24, #3\n");
            out.push_str("    adds x9, x9, #24\n");
            out.push_str(&format!("    b.cs .Lappend_{}_overflow\n", name));
            out.push_str("    mov x0, x9\n");
            out.push_str("    bl _malloc\n");
            out.push_str(&format!("    cbz x0, .Lappend_{}_oom\n", name));
            out.push_str("    mov x23, x0\n");
            out.push_str("    add x0, x23, #24\n");
            out.push_str("    mov x1, x19\n");
            out.push_str("    lsl x2, x21, #3\n");
            out.push_str("    bl _memcpy\n");
            out.push_str("    add x9, x23, #24\n");
            out.push_str("    str x20, [x9, x21, lsl #3]\n");
            out.push_str("    add x9, x21, #1\n");
            out.push_str("    str x9, [x23]\n");
            out.push_str("    str x24, [x23, #8]\n");
            out.push_str("    mov x9, #1\n");
            out.push_str("    str x9, [x23, #16]\n");
            out.push_str("    ldr x9, [x19, #-8]\n");
            out.push_str("    cmp x9, #1\n");
            out.push_str(&format!("    b.ne .Lappend_{}_shared\n", name));
            out.push_str("    sub x0, x19, #24\n");
            out.push_str("    bl _free\n");
            out.push_str(&format!("    b .Lappend_{}_ret\n", name));
            out.push_str(&format!(".Lappend_{}_shared:\n", name));
            out.push_str("    sub x9, x9, #1\n");
            out.push_str("    str x9, [x19, #-8]\n");
            if Self::release_label(&elem).is_some() {
                // The old block survives and keeps its element
                // references; the new block is an additional owner, so
                // retain each copied heap element. x22 is the loop
                // index (the capacity is no longer needed), x21 still
                // holds the old length, and x9/x0 are reloaded on
                // every iteration because ___nexa_retain clobbers x9.
                out.push_str("    mov x22, xzr\n");
                out.push_str(&format!(".Lappend_{}_retain:\n", name));
                out.push_str("    cmp x22, x21\n");
                out.push_str(&format!("    b.hs .Lappend_{}_ret\n", name));
                out.push_str("    add x9, x23, #24\n");
                out.push_str("    ldr x0, [x9, x22, lsl #3]\n");
                out.push_str("    bl ___nexa_retain\n");
                out.push_str("    add x22, x22, #1\n");
                out.push_str(&format!("    b .Lappend_{}_retain\n", name));
            }
            out.push_str(&format!(".Lappend_{}_ret:\n", name));
            out.push_str("    add x0, x23, #24\n");
            out.push_str(&format!(".Lappend_{}_done:\n", name));
            out.push_str("    ldp x25, x26, [sp], #16\n");
            out.push_str("    ldp x23, x24, [sp], #16\n");
            out.push_str("    ldp x21, x22, [sp], #16\n");
            out.push_str("    ldp x19, x20, [sp], #16\n");
            out.push_str("    ldp x29, x30, [sp], #16\n");
            out.push_str("    ret\n");
            out.push_str(&format!(".Lappend_{}_overflow:\n", name));
            out.push_str("    adrp x0, .Lerr_arr_size@PAGE\n");
            out.push_str("    add x0, x0, .Lerr_arr_size@PAGEOFF\n");
            out.push_str("    mov x1, x25\n");
            out.push_str("    bl ___nexa_runtime_error\n");
            out.push_str(&format!(".Lappend_{}_oom:\n", name));
            out.push_str("    adrp x0, .Lerr_oom@PAGE\n");
            out.push_str("    add x0, x0, .Lerr_oom@PAGEOFF\n");
            out.push_str("    mov x1, x25\n");
            out.push_str("    bl ___nexa_runtime_error\n");
        }
    }

    /// Emit one print helper per struct type. `___nexa_print_<Name>`
    /// prints `Name{f1: v1, f2: v2}` (field names, matching NEXA literal
    /// syntax) with NO trailing newline; the `print()` call site adds
    /// it with `putchar('\n')`. A null pointer prints `null`. Nested
    /// structs recurse; string fields print unquoted; float fields use
    /// the shared `___nexa_format_float` so whole values show as `4.0`.
    /// The struct pointer lives in x19 across the printf calls and a
    /// 48-byte float buffer sits at [sp]; every stack adjustment is a
    /// multiple of 16, so SP stays 16-byte aligned at every call.
    fn emit_struct_print_helpers(&mut self, out: &mut String) {
        let mut names: Vec<&String> = self.analyzed.structs.keys().collect();
        names.sort();
        for name in names {
            let def = &self.analyzed.structs[name];
            out.push_str(&format!(
                ".globl ___nexa_print_{}\n___nexa_print_{}:\n",
                name, name
            ));
            out.push_str(&format!("    cbz x0, .Lprint_{}_null\n", name));
            out.push_str("    stp x29, x30, [sp, #-16]!\n    mov x29, sp\n");
            out.push_str("    str x19, [sp, #-16]!\n    mov x19, x0\n");
            out.push_str("    sub sp, sp, #48\n");
            let open = self.intern_string(&format!("{}{{", name));
            out.push_str(&format!(
                "    adrp x0, .LC_fmt_str@PAGE\n    add x0, x0, .LC_fmt_str@PAGEOFF\n    adrp x1, {}@PAGE\n    add x1, x1, {}@PAGEOFF\n    bl _printf\n",
                open, open
            ));
            for (i, (field_name, field_ty)) in def.fields.iter().enumerate() {
                if i > 0 {
                    let sep = self.intern_string(", ");
                    out.push_str(&format!(
                        "    adrp x0, .LC_fmt_str@PAGE\n    add x0, x0, .LC_fmt_str@PAGEOFF\n    adrp x1, {}@PAGE\n    add x1, x1, {}@PAGEOFF\n    bl _printf\n",
                        sep, sep
                    ));
                }
                let field_lbl = self.intern_string(&format!("{}: ", field_name));
                out.push_str(&format!(
                    "    adrp x0, .LC_fmt_str@PAGE\n    add x0, x0, .LC_fmt_str@PAGEOFF\n    adrp x1, {}@PAGE\n    add x1, x1, {}@PAGEOFF\n    bl _printf\n",
                    field_lbl, field_lbl
                ));
                match field_ty {
                    Type::Int | Type::Bool => {
                        if *field_ty == Type::Bool {
                            out.push_str(&format!(
                                "    ldr x9, [x19, #{}]\n    cbz x9, .Lprint_{}_f{}_false\n    adrp x1, .LC_bool_true@PAGE\n    add x1, x1, .LC_bool_true@PAGEOFF\n    b .Lprint_{}_f{}_done\n.Lprint_{}_f{}_false:\n    adrp x1, .LC_bool_false@PAGE\n    add x1, x1, .LC_bool_false@PAGEOFF\n.Lprint_{}_f{}_done:\n    adrp x0, .LC_fmt_str@PAGE\n    add x0, x0, .LC_fmt_str@PAGEOFF\n    bl _printf\n",
                                8 * i, name, i, name, i, name, i, name, i
                            ));
                        } else {
                            out.push_str(&format!(
                                "    adrp x0, .LC_fmt_int_plain@PAGE\n    add x0, x0, .LC_fmt_int_plain@PAGEOFF\n    ldr x1, [x19, #{}]\n    bl _printf\n",
                                8 * i
                            ));
                        }
                    }
                    Type::Float => {
                        out.push_str(&format!(
                            "    ldr d0, [x19, #{}]\n    mov x0, sp\n    bl ___nexa_format_float\n    adrp x0, .LC_fmt_str@PAGE\n    add x0, x0, .LC_fmt_str@PAGEOFF\n    mov x1, sp\n    bl _printf\n",
                            8 * i
                        ));
                    }
                    Type::String => {
                        out.push_str(&format!(
                            "    adrp x0, .LC_fmt_str@PAGE\n    add x0, x0, .LC_fmt_str@PAGEOFF\n    ldr x1, [x19, #{}]\n    bl _printf\n",
                            8 * i
                        ));
                    }
                    Type::Struct(nested) => {
                        out.push_str(&format!(
                            "    ldr x0, [x19, #{}]\n    bl ___nexa_print_{}\n",
                            8 * i, nested
                        ));
                    }
                    Type::Enum(_, _) => {
                        out.push_str(&format!(
                            "    ldr x0, [x19, #{}]\n    bl {}\n",
                            8 * i,
                            Self::enum_print_label(field_ty)
                        ));
                    }
                    _ => unreachable!("struct fields are Int/Float/String/Bool/struct/enum"),
                }
            }
            let close = self.intern_string("}");
            out.push_str(&format!(
                "    adrp x0, .LC_fmt_str@PAGE\n    add x0, x0, .LC_fmt_str@PAGEOFF\n    adrp x1, {}@PAGE\n    add x1, x1, {}@PAGEOFF\n    bl _printf\n",
                close, close
            ));
            out.push_str("    add sp, sp, #48\n    ldr x19, [sp], #16\n    ldp x29, x30, [sp], #16\n    ret\n");
            out.push_str(&format!(
                ".Lprint_{}_null:\n    adrp x0, .LC_fmt_str@PAGE\n    add x0, x0, .LC_fmt_str@PAGEOFF\n    adrp x1, .LC_struct_null@PAGE\n    add x1, x1, .LC_struct_null@PAGEOFF\n    bl _printf\n    ret\n",
                name
            ));
        }
    }

    /// Emit one equality helper per struct type. `___nexa_struct_eq_<Name>`
    /// compares two struct pointers field by field and returns 1 when
    /// equal, 0 otherwise. Both null counts as equal, one null as
    /// unequal. Int/Bool fields compare as integers; float fields use
    /// `fcmp` with the unordered check so NaN != NaN; string fields use
    /// `___nexa_str_eq`; nested structs recurse. The pointers live in
    /// x19/x20 across the calls; the frame adjustments are multiples of
    /// 16, so SP stays 16-byte aligned at every call.
    fn emit_struct_eq_helpers(&self, out: &mut String) {
        let mut names: Vec<&String> = self.analyzed.structs.keys().collect();
        names.sort();
        for name in names {
            let def = &self.analyzed.structs[name];
            out.push_str(&format!(
                ".globl ___nexa_struct_eq_{}\n___nexa_struct_eq_{}:\n",
                name, name
            ));
            out.push_str(&format!("    cbz x0, .Leq_{}_a_null\n", name));
            out.push_str(&format!("    cbz x1, .Leq_{}_one_null\n", name));
            out.push_str(&format!("    b .Leq_{}_compare\n", name));
            out.push_str(&format!(
                ".Leq_{}_a_null:\n    cbz x1, .Leq_{}_both_null\n.Leq_{}_one_null:\n    mov x0, #0\n    ret\n.Leq_{}_both_null:\n    mov x0, #1\n    ret\n",
                name, name, name, name
            ));
            out.push_str(&format!(".Leq_{}_compare:\n", name));
            out.push_str("    stp x29, x30, [sp, #-16]!\n    mov x29, sp\n");
            out.push_str("    stp x19, x20, [sp, #-16]!\n    mov x19, x0\n    mov x20, x1\n");
            for (i, (_, field_ty)) in def.fields.iter().enumerate() {
                match field_ty {
                    Type::Int | Type::Bool => {
                        out.push_str(&format!(
                            "    ldr x9, [x19, #{}]\n    ldr x10, [x20, #{}]\n    cmp x9, x10\n    b.ne .Leq_{}_false\n",
                            8 * i, 8 * i, name
                        ));
                    }
                    Type::Float => {
                        out.push_str(&format!(
                            "    ldr d0, [x19, #{}]\n    ldr d1, [x20, #{}]\n    fcmp d0, d1\n    b.vs .Leq_{}_false\n    b.ne .Leq_{}_false\n",
                            8 * i, 8 * i, name, name
                        ));
                    }
                    Type::String => {
                        out.push_str(&format!(
                            "    ldr x0, [x19, #{}]\n    ldr x1, [x20, #{}]\n    bl ___nexa_str_eq\n    cbz x0, .Leq_{}_false\n",
                            8 * i, 8 * i, name
                        ));
                    }
                    Type::Struct(nested) => {
                        out.push_str(&format!(
                            "    ldr x0, [x19, #{}]\n    ldr x1, [x20, #{}]\n    bl ___nexa_struct_eq_{}\n    cbz x0, .Leq_{}_false\n",
                            8 * i, 8 * i, nested, name
                        ));
                    }
                    Type::Enum(_, _) => {
                        // Enum equality is tag + payload, via the
                        // enum's equality helper.
                        out.push_str(&format!(
                            "    ldr x0, [x19, #{}]\n    ldr x1, [x20, #{}]\n    bl {}\n    cbz x0, .Leq_{}_false\n",
                            8 * i,
                            8 * i,
                            Self::enum_eq_label(field_ty),
                            name
                        ));
                    }
                    _ => unreachable!("struct fields are Int/Float/String/Bool/struct/enum"),
                }
            }
            out.push_str(&format!(
                "    mov x0, #1\n    b .Leq_{}_done\n.Leq_{}_false:\n    mov x0, #0\n.Leq_{}_done:\n    ldp x19, x20, [sp], #16\n    ldp x29, x30, [sp], #16\n    ret\n",
                name, name, name
            ));
        }
    }

    /// The singleton label for one payload-less variant of an enum
    /// instantiation. The block is `[refcount = 0][tag][zero payload
    /// words...]` in `.data`, sized like a heap block of the same
    /// enum; the value points at the tag (label + 8), so the
    /// refcount sits at [ptr - 8] like every other heap value, and 0
    /// makes it immortal. The non-generic form keeps the slice-1
    /// name.
    fn enum_singleton_label(ty: &Type, variant: &str) -> String {
        match ty {
            Type::Enum(name, args) if args.is_empty() => {
                format!("___nexa_enum_{}_{}", name, variant)
            }
            Type::Enum(name, args) => {
                let mut label = format!("___nexa_enum_{}_{}", name, args.len());
                for arg in args {
                    label.push('_');
                    label.push_str(&Self::type_mangle(arg));
                }
                label.push('_');
                label.push_str(variant);
                label
            }
            _ => unreachable!("enum singleton label for a non-enum type"),
        }
    }

    /// Emit the `.data` singletons for every payload-less variant of
    /// every reachable enum instantiation.
    fn emit_enum_data(analyzed: &AnalyzedProgram, data: &mut String) {
        let mut tys: Vec<Type> = reachable_types(analyzed)
            .into_iter()
            .filter(|ty| matches!(ty, Type::Enum(_, _)))
            .collect();
        tys.sort_by_key(|ty| Self::type_mangle(ty));
        tys.dedup_by_key(|ty| Self::type_mangle(ty));
        for ty in tys {
            let name = match &ty {
                Type::Enum(name, _) => name.clone(),
                _ => unreachable!(),
            };
            let def = &analyzed.enums[&name];
            for (tag, variant) in def.variants.iter().enumerate() {
                if !variant.payload.is_empty() {
                    continue;
                }
                data.push_str("    .balign 8\n");
                data.push_str(&format!(
                    "{}:\n    .quad 0\n    .quad {}\n",
                    Self::enum_singleton_label(&ty, &variant.name),
                    tag
                ));
                for _ in 0..def.max_payload() {
                    data.push_str("    .quad 0\n");
                }
            }
        }
    }

    /// If `expr` is an enum value written directly (`Screen.List` or
    /// the parenthesized/typed form), its (enum, variant) names. A
    /// bare enum name can never be a variable, so the field-access
    /// shape is unambiguous.
    fn enum_value_of(&self, expr: &Expr) -> Option<(String, String)> {
        match expr {
            Expr::EnumLit {
                enum_name, variant, ..
            } => Some((enum_name.name.clone(), variant.name.clone())),
            Expr::Field { base, field, .. } => match base.as_ref() {
                Expr::Variable { name } if self.analyzed.enums.contains_key(&name.name) => {
                    Some((name.name.clone(), field.name.clone()))
                }
                _ => None,
            },
            _ => None,
        }
    }

    /// Emit release, print and equality helpers per reachable enum
    /// instantiation.
    ///
    /// Release: null and immortal (refcount 0, the singletons) are
    /// no-ops; at zero the heap payloads release and the block
    /// frees. All but the last heap payload release by call; the
    /// block then frees and control tail-jumps to the last heap
    /// payload's release, so a deep recursive chain (a `List` of a
    /// million `Cons`) releases in constant stack.
    ///
    /// Print: `Shape.Circle(2.0)` with no trailing newline; a null
    /// pointer prints `null`. String payloads print unquoted,
    /// matching struct print. Array payloads cannot be printed
    /// (semantics rejects them); the helper still emits a
    /// placeholder so it always assembles.
    ///
    /// Equality: tag + payload, recursively; float payloads use
    /// `fcmp` with the unordered check so NaN != NaN. The last
    /// recursive payload compares by tail jump.
    fn emit_enum_helpers(&mut self, out: &mut String) {
        for ty in self.enum_instantiations() {
            let (name, args) = match &ty {
                Type::Enum(name, args) => (name.clone(), args.clone()),
                _ => unreachable!(),
            };
            let def = self.analyzed.enums[&name].instantiated(&args);
            let uniq = Self::type_mangle(&ty);
            let release_label = Self::release_label(&ty).unwrap();
            let print_label = Self::enum_print_label(&ty);
            let eq_label = Self::enum_eq_label(&ty);
            let any_heap_payload = def
                .variants
                .iter()
                .any(|v| v.payload.iter().any(|t| t.is_heap()));

            // ---- release ----
            out.push_str(&format!(".globl {0}\n{0}:\n", release_label));
            out.push_str(&format!("    cbz x0, .Lrelenum_{}_done\n", uniq));
            out.push_str("    ldr x9, [x0, #-8]\n");
            out.push_str(&format!("    cbz x9, .Lrelenum_{}_done\n", uniq));
            out.push_str("    sub x9, x9, #1\n");
            out.push_str("    str x9, [x0, #-8]\n");
            out.push_str(&format!("    cbnz x9, .Lrelenum_{}_done\n", uniq));
            if !any_heap_payload {
                out.push_str("    sub x0, x0, #8\n    b _free\n");
            } else {
                self.emit_helper_stack_check(out);
                out.push_str("    stp x29, x30, [sp, #-16]!\n    mov x29, sp\n");
                out.push_str("    stp x19, x20, [sp, #-16]!\n    mov x19, x0\n");
                for (tag, variant) in def.variants.iter().enumerate() {
                    let heap_payloads: Vec<(usize, String)> = variant
                        .payload
                        .iter()
                        .enumerate()
                        .filter_map(|(i, t)| Self::release_label(t).map(|l| (i, l)))
                        .collect();
                    if heap_payloads.is_empty() {
                        continue;
                    }
                    out.push_str(&format!(
                        "    ldr x9, [x19]\n    cmp x9, #{}\n    b.ne .Lrelenum_{}_next{}\n",
                        tag, uniq, tag
                    ));
                    let (last_i, last_label) = heap_payloads.last().unwrap().clone();
                    for (i, label) in &heap_payloads[..heap_payloads.len() - 1] {
                        out.push_str(&format!(
                            "    ldr x0, [x19, #{}]\n    bl {}\n",
                            8 + 8 * i,
                            label
                        ));
                    }
                    out.push_str(&format!("    ldr x20, [x19, #{}]\n", 8 + 8 * last_i));
                    out.push_str("    sub x0, x19, #8\n    bl _free\n");
                    out.push_str("    mov x0, x20\n");
                    out.push_str("    ldp x19, x20, [sp], #16\n");
                    out.push_str("    ldp x29, x30, [sp], #16\n");
                    out.push_str(&format!("    b {}\n", last_label));
                    out.push_str(&format!(".Lrelenum_{}_next{}:\n", uniq, tag));
                }
                out.push_str("    sub x0, x19, #8\n    bl _free\n");
                out.push_str("    ldp x19, x20, [sp], #16\n");
                out.push_str("    ldp x29, x30, [sp], #16\n");
                out.push_str("    ret\n");
            }
            out.push_str(&format!(".Lrelenum_{}_done:\n    ret\n", uniq));

            // ---- print ----
            out.push_str(&format!(".globl {0}\n{0}:\n", print_label));
            out.push_str(&format!("    cbz x0, .Lprintenum_{}_null\n", uniq));
            self.emit_helper_stack_check(out);
            out.push_str("    stp x29, x30, [sp, #-16]!\n    mov x29, sp\n");
            out.push_str("    str x19, [sp, #-16]!\n    mov x19, x0\n");
            out.push_str("    sub sp, sp, #48\n");
            for (tag, variant) in def.variants.iter().enumerate() {
                out.push_str(&format!(
                    "    ldr x9, [x19]\n    cmp x9, #{}\n    b.ne .Lprintenum_{}_v{}\n",
                    tag, uniq, tag
                ));
                let head = if variant.payload.is_empty() {
                    format!("{}.{}", name, variant.name)
                } else {
                    format!("{}.{}(", name, variant.name)
                };
                let head_lbl = self.intern_string(&head);
                out.push_str(&format!(
                    "    adrp x0, .LC_fmt_str@PAGE\n    add x0, x0, .LC_fmt_str@PAGEOFF\n    adrp x1, {}@PAGE\n    add x1, x1, {}@PAGEOFF\n    bl _printf\n",
                    head_lbl, head_lbl
                ));
                for (i, payload_ty) in variant.payload.iter().enumerate() {
                    if i > 0 {
                        let sep = self.intern_string(", ");
                        out.push_str(&format!(
                            "    adrp x0, .LC_fmt_str@PAGE\n    add x0, x0, .LC_fmt_str@PAGEOFF\n    adrp x1, {}@PAGE\n    add x1, x1, {}@PAGEOFF\n    bl _printf\n",
                            sep, sep
                        ));
                    }
                    let off = 8 + 8 * i;
                    match payload_ty {
                        Type::Int => {
                            out.push_str(&format!(
                                "    adrp x0, .LC_fmt_int_plain@PAGE\n    add x0, x0, .LC_fmt_int_plain@PAGEOFF\n    ldr x1, [x19, #{}]\n    bl _printf\n",
                                off
                            ));
                        }
                        Type::Bool => {
                            out.push_str(&format!(
                                "    ldr x9, [x19, #{}]\n    cbz x9, .Lprintenum_{}_v{}_p{}_false\n    adrp x1, .LC_bool_true@PAGE\n    add x1, x1, .LC_bool_true@PAGEOFF\n    b .Lprintenum_{}_v{}_p{}_done\n.Lprintenum_{}_v{}_p{}_false:\n    adrp x1, .LC_bool_false@PAGE\n    add x1, x1, .LC_bool_false@PAGEOFF\n.Lprintenum_{}_v{}_p{}_done:\n    adrp x0, .LC_fmt_str@PAGE\n    add x0, x0, .LC_fmt_str@PAGEOFF\n    bl _printf\n",
                                off, uniq, tag, i, uniq, tag, i, uniq, tag, i, uniq, tag, i
                            ));
                        }
                        Type::Float => {
                            out.push_str(&format!(
                                "    ldr d0, [x19, #{}]\n    mov x0, sp\n    bl ___nexa_format_float\n    adrp x0, .LC_fmt_str@PAGE\n    add x0, x0, .LC_fmt_str@PAGEOFF\n    mov x1, sp\n    bl _printf\n",
                                off
                            ));
                        }
                        Type::String => {
                            out.push_str(&format!(
                                "    adrp x0, .LC_fmt_str@PAGE\n    add x0, x0, .LC_fmt_str@PAGEOFF\n    ldr x1, [x19, #{}]\n    bl _printf\n",
                                off
                            ));
                        }
                        Type::Struct(nested) => {
                            out.push_str(&format!(
                                "    ldr x0, [x19, #{}]\n    bl ___nexa_print_{}\n",
                                off, nested
                            ));
                        }
                        Type::Enum(_, _) => {
                            out.push_str(&format!(
                                "    ldr x0, [x19, #{}]\n    bl {}\n",
                                off,
                                Self::enum_print_label(payload_ty)
                            ));
                        }
                        _ => {
                            // Array payload: print is rejected by
                            // semantics; keep the helper assemblable.
                            let ph = self.intern_string("[...]");
                            out.push_str(&format!(
                                "    adrp x0, .LC_fmt_str@PAGE\n    add x0, x0, .LC_fmt_str@PAGEOFF\n    adrp x1, {}@PAGE\n    add x1, x1, {}@PAGEOFF\n    bl _printf\n",
                                ph, ph
                            ));
                        }
                    }
                }
                if !variant.payload.is_empty() {
                    let close = self.intern_string(")");
                    out.push_str(&format!(
                        "    adrp x0, .LC_fmt_str@PAGE\n    add x0, x0, .LC_fmt_str@PAGEOFF\n    adrp x1, {}@PAGE\n    add x1, x1, {}@PAGEOFF\n    bl _printf\n",
                        close, close
                    ));
                }
                out.push_str(&format!("    b .Lprintenum_{}_done\n", uniq));
                out.push_str(&format!(".Lprintenum_{}_v{}:\n", uniq, tag));
            }
            out.push_str(&format!(
                ".Lprintenum_{}_done:\n    add sp, sp, #48\n    ldr x19, [sp], #16\n    ldp x29, x30, [sp], #16\n    ret\n",
                uniq
            ));
            out.push_str(&format!(
                ".Lprintenum_{}_null:\n    adrp x0, .LC_fmt_str@PAGE\n    add x0, x0, .LC_fmt_str@PAGEOFF\n    adrp x1, .LC_struct_null@PAGE\n    add x1, x1, .LC_struct_null@PAGEOFF\n    b _printf\n",
                uniq
            ));

            // ---- equality ----
            out.push_str(&format!(".globl {0}\n{0}:\n", eq_label));
            out.push_str(&format!("    cbz x0, .Leqenum_{}_a_null\n", uniq));
            out.push_str(&format!("    cbz x1, .Leqenum_{}_one_null\n", uniq));
            out.push_str(&format!("    b .Leqenum_{}_compare\n", uniq));
            out.push_str(&format!(
                ".Leqenum_{}_a_null:\n    cbz x1, .Leqenum_{}_both_null\n.Leqenum_{}_one_null:\n    mov x0, #0\n    ret\n.Leqenum_{}_both_null:\n    mov x0, #1\n    ret\n",
                uniq, uniq, uniq, uniq
            ));
            out.push_str(&format!(".Leqenum_{}_compare:\n", uniq));
            self.emit_helper_stack_check(out);
            out.push_str("    stp x29, x30, [sp, #-16]!\n    mov x29, sp\n");
            out.push_str("    stp x19, x20, [sp, #-16]!\n    mov x19, x0\n    mov x20, x1\n");
            out.push_str(&format!(
                "    ldr x9, [x19]\n    ldr x10, [x20]\n    cmp x9, x10\n    b.ne .Leqenum_{}_false\n",
                uniq
            ));
            for (tag, variant) in def.variants.iter().enumerate() {
                if variant.payload.is_empty() {
                    continue;
                }
                out.push_str(&format!(
                    "    ldr x9, [x19]\n    cmp x9, #{}\n    b.ne .Leqenum_{}_next{}\n",
                    tag, uniq, tag
                ));
                let recursive: Vec<usize> = variant
                    .payload
                    .iter()
                    .enumerate()
                    .filter(|(_, t)| matches!(t, Type::String | Type::Struct(_) | Type::Enum(_, _)))
                    .map(|(i, _)| i)
                    .collect();
                let tail_i = recursive.last().copied();
                for (i, payload_ty) in variant.payload.iter().enumerate() {
                    let off = 8 + 8 * i;
                    let is_tail = Some(i) == tail_i;
                    match payload_ty {
                        Type::Int | Type::Bool => {
                            out.push_str(&format!(
                                "    ldr x9, [x19, #{}]\n    ldr x10, [x20, #{}]\n    cmp x9, x10\n    b.ne .Leqenum_{}_false\n",
                                off, off, uniq
                            ));
                        }
                        Type::Float => {
                            out.push_str(&format!(
                                "    ldr d0, [x19, #{}]\n    ldr d1, [x20, #{}]\n    fcmp d0, d1\n    b.vs .Leqenum_{}_false\n    b.ne .Leqenum_{}_false\n",
                                off, off, uniq, uniq
                            ));
                        }
                        Type::String | Type::Struct(_) | Type::Enum(_, _) => {
                            let label = match payload_ty {
                                Type::String => "___nexa_str_eq".to_string(),
                                Type::Struct(n) => format!("___nexa_struct_eq_{}", n),
                                _ => Self::enum_eq_label(payload_ty),
                            };
                            if is_tail {
                                out.push_str(&format!(
                                    "    ldr x0, [x19, #{}]\n    ldr x1, [x20, #{}]\n    ldp x19, x20, [sp], #16\n    ldp x29, x30, [sp], #16\n    b {}\n",
                                    off, off, label
                                ));
                            } else {
                                out.push_str(&format!(
                                    "    ldr x0, [x19, #{}]\n    ldr x1, [x20, #{}]\n    bl {}\n    cbz x0, .Leqenum_{}_false\n",
                                    off, off, label, uniq
                                ));
                            }
                        }
                        _ => {
                            // Array payload: equality is rejected by
                            // semantics; keep the helper assemblable.
                            out.push_str(&format!("    b .Leqenum_{}_false\n", uniq));
                        }
                    }
                }
                out.push_str(&format!("    b .Leqenum_{}_true\n", uniq));
                out.push_str(&format!(".Leqenum_{}_next{}:\n", uniq, tag));
            }
            out.push_str(&format!(
                ".Leqenum_{}_true:\n    mov x0, #1\n    b .Leqenum_{}_done\n.Leqenum_{}_false:\n    mov x0, #0\n.Leqenum_{}_done:\n    ldp x19, x20, [sp], #16\n    ldp x29, x30, [sp], #16\n    ret\n",
                uniq, uniq, uniq, uniq
            ));
        }
    }

    /// Zero this function's memory-resident heap slots (String/Struct/
    /// Array/Enum), so a first store into one releases a null pointer
    /// instead of garbage, and the exit release of a never-assigned
    /// local is a null no-op. Register-resident heap slots are zeroed
    /// by `zero_heap_regs`; state slots live in the zero-initialized
    /// global array. Everything else (Int/Float/Bool slots and the
    /// expression temps) is always stored before it is read, so it
    /// needs no initialization. The frame is sized for the whole
    /// program, so zeroing all of it here made every call cost grow
    /// with program size instead of with this function's own heap
    /// locals. Uses xzr only, so the argument registers (x0..x5,
    /// d0..d5) survive. Must run before any parameter is stored.
    fn zero_heap_frame_slots(&self, slots: &HashSet<usize>, out: &mut String) {
        let mut heap_slots: Vec<usize> = slots
            .iter()
            .copied()
            .filter(|slot| {
                self.slot_reg(*slot).is_none()
                    && !self.is_state_slot(*slot)
                    && self
                        .analyzed
                        .slot_types
                        .get(*slot)
                        .is_some_and(|ty| ty.is_heap())
            })
            .collect();
        heap_slots.sort_unstable();
        for slot in heap_slots {
            out.push_str(&format!(
                "    str xzr, [x29, #{}]
",
                -(self.offset(slot) as i64)
            ));
        }
    }

    /// Emit a compile-time constant value (used by constant folding).
    fn emit_const(&mut self, value: &ConstVal, out: &mut String) {
        match value {
            ConstVal::Int(v) => emit_mov_imm(out, "x0", *v),
            ConstVal::Bool(v) => {
                out.push_str(&format!("    mov x0, #{}\n", if *v { 1 } else { 0 }))
            }
            ConstVal::Float(v) => {
                let label = self.label("float");
                self.floats.push((label.clone(), v.to_bits()));
                out.push_str(&format!(
                    "    adrp x9, {}@PAGE\n    ldr d0, [x9, {}@PAGEOFF]\n",
                    label, label
                ));
            }
            ConstVal::Str(v) => {
                let label = self.label("str");
                self.strings.push((label.clone(), v.clone()));
                out.push_str(&format!(
                    "    adrp x0, {}@PAGE\n    add x0, x0, {}@PAGEOFF\n",
                    label, label
                ));
            }
        }
    }

    /// The register a slot lives in, if it was allocated one.
    fn slot_reg(&self, slot: usize) -> Option<&'static str> {
        self.reg_alloc.reg(slot)
    }

    /// Load a pointer-valued slot (a String or Struct) into x0.
    fn load_ptr_slot(&self, slot: usize, out: &mut String) {
        if let Some(reg) = self.slot_reg(slot) {
            out.push_str(&format!("    mov x0, {}\n", reg));
            return;
        }
        if self.is_state_slot(slot) {
            out.push_str("    adrp x9, ___nexa_ui_state@PAGE\n    add x9, x9, ___nexa_ui_state@PAGEOFF\n");
            out.push_str(&format!("    ldr x0, [x9, #{}]\n", slot * 8));
        } else {
            out.push_str(&format!("    ldr x0, [x29, #{}]\n", -(self.offset(slot) as i64)));
        }
    }

    /// All binding slots referenced by these statements (declarations,
    /// assignments, and every variable read in an expression), including
    /// nested blocks. Nested actions and UI apps are separate functions
    /// and are NOT descended into.
    fn slots_in_stmts(&self, stmts: &[Stmt]) -> HashSet<usize> {
        let mut slots = HashSet::new();
        for stmt in stmts {
            match stmt {
                Stmt::Let { name, value, .. }
                | Stmt::Var { name, value, .. }
                | Stmt::Const { name, value, .. } => {
                    slots.insert(self.binding(name.span));
                    self.slots_in_expr(value, &mut slots);
                }
                Stmt::Assign { target, value, .. } => {
                    self.slots_in_expr(target, &mut slots);
                    self.slots_in_expr(value, &mut slots);
                }
                Stmt::Expr(expr) | Stmt::Return { value: Some(expr), .. } => {
                    self.slots_in_expr(expr, &mut slots);
                }
                Stmt::If {
                    condition,
                    then_branch,
                    else_branch,
                    ..
                } => {
                    self.slots_in_expr(condition, &mut slots);
                    slots.extend(self.slots_in_stmts(&then_branch.statements));
                    if let Some(eb) = else_branch {
                        slots.extend(self.slots_in_stmts(&eb.statements));
                    }
                }
                Stmt::While { condition, body, .. } => {
                    self.slots_in_expr(condition, &mut slots);
                    slots.extend(self.slots_in_stmts(&body.statements));
                }
                Stmt::Repeat { count, body, .. } => {
                    self.slots_in_expr(count, &mut slots);
                    slots.extend(self.slots_in_stmts(&body.statements));
                }
                Stmt::For {
                    item,
                    index,
                    iterable,
                    body,
                    span,
                } => {
                    let loop_slots = self.analyzed.for_loops[span];
                    slots.insert(loop_slots.array);
                    slots.insert(loop_slots.counter);
                    slots.insert(self.binding(item.span));
                    if let Some(index) = index {
                        slots.insert(self.binding(index.span));
                    }
                    self.slots_in_expr(iterable, &mut slots);
                    slots.extend(self.slots_in_stmts(&body.statements));
                }
                Stmt::Match { target, arms, .. } => {
                    self.slots_in_expr(target, &mut slots);
                    for arm in arms {
                        if let Pattern::Variant { bindings, .. } = &arm.pattern {
                            for binding in bindings {
                                if binding.name != "_" {
                                    slots.insert(self.binding(binding.span));
                                }
                            }
                        }
                        slots.extend(self.slots_in_stmts(&arm.body.statements));
                    }
                }
                Stmt::Action { .. } | Stmt::UiApp { .. } => {}
                Stmt::Import { .. }
                | Stmt::StructDecl { .. }
                | Stmt::EnumDecl { .. }
                | Stmt::Break { .. }
                | Stmt::Continue { .. }
                | Stmt::Return { value: None, .. } => {}
            }
        }
        slots
    }

    /// Collect the binding slots read by an expression, recursively.
    fn slots_in_expr(&self, expr: &Expr, out: &mut HashSet<usize>) {
        match expr {
            Expr::Variable { name } => {
                out.insert(self.binding(name.span));
            }
            Expr::Literal { .. } => {}
            Expr::Unary { expr, .. } => self.slots_in_expr(expr, out),
            Expr::Binary { left, right, .. } => {
                self.slots_in_expr(left, out);
                self.slots_in_expr(right, out);
            }
            Expr::Call { args, .. } => {
                for arg in args {
                    self.slots_in_expr(arg, out);
                }
            }
            Expr::StructLit { fields, .. } => {
                for (_, value) in fields {
                    self.slots_in_expr(value, out);
                }
            }
            Expr::EnumLit { args, .. } => {
                for arg in args {
                    self.slots_in_expr(arg, out);
                }
            }
            Expr::Field { base, .. } => {
                // `Screen.List` reads no variable.
                if self.enum_value_of(expr).is_none() {
                    self.slots_in_expr(base, out);
                }
            }
            Expr::Array { elements, .. } => {
                for element in elements {
                    self.slots_in_expr(element, out);
                }
            }
            Expr::Index { base, index, .. } => {
                self.slots_in_expr(base, out);
                self.slots_in_expr(index, out);
            }
        }
    }

    /// The registers a set of slots is allocated to, split into the
    /// callee-saved integer registers (to save/restore in the prologue
    /// and epilogue) and the float registers (callee-saved here, so no
    /// spilling is needed). Both lists are in a deterministic order.
    fn regs_for_slots(
        &self,
        slots: &HashSet<usize>,
    ) -> (Vec<&'static str>, Vec<(usize, &'static str)>) {
        let mut int_regs: Vec<&'static str> = Vec::new();
        let mut float_regs: Vec<(usize, &'static str)> = Vec::new();
        for slot in slots {
            if let Some(reg) = self.slot_reg(*slot) {
                if self.analyzed.slot_types.get(*slot) == Some(&Type::Float) {
                    float_regs.push((*slot, reg));
                } else {
                    int_regs.push(reg);
                }
            }
        }
        int_regs.sort();
        int_regs.dedup();
        float_regs.sort_by_key(|(_, reg)| *reg);
        float_regs.dedup_by_key(|(_, reg)| *reg);
        (int_regs, float_regs)
    }

    /// Zero the registers holding this function's heap values
    /// (Struct/Array/Enum), so the first store's release is a null no-op.
    /// Called at function entry, after the frame is set up.
    fn zero_heap_regs(&self, slots: &HashSet<usize>, out: &mut String) {
        for slot in slots {
            if let Some(reg) = self.slot_reg(*slot) {
                if matches!(
                    self.analyzed.slot_types.get(*slot),
                    Some(Type::Struct(_)) | Some(Type::Array(_)) | Some(Type::Enum(_, _))
                ) {
                    out.push_str(&format!("    mov {}, #0\n", reg));
                }
            }
        }
    }

    /// Float registers are callee-saved on AArch64, so they survive
    /// calls: spilling and reloading are no-ops.
    fn spill_float_regs(&self, _out: &mut String) {}

    /// Float registers are callee-saved on AArch64, so they survive
    /// calls: spilling and reloading are no-ops.
    fn reload_float_regs(&self, _out: &mut String) {}

    /// Bounds-checked element store for `a[i] = v`. The base, index and
    /// value are evaluated into temps first, then the same bounds check as
    /// the element load runs before the store.
    fn gen_index_assign(
        &mut self,
        base: &Expr,
        index: &Expr,
        value: &Expr,
        span: Span,
        depth: usize,
        out: &mut String,
    ) {
        let base_ty = self.gen_expr(base, depth, out);
        let base_temp = self.temp_offset(depth);
        store_temp(out, &base_ty, base_temp);
        let _index_ty = self.gen_expr(index, depth + 1, out);
        let index_temp = self.temp_offset(depth + 1);
        store_temp(out, &Type::Int, index_temp);
        let value_ty = self.gen_expr(value, depth + 2, out);
        let value_temp = self.temp_offset(depth + 2);
        store_temp(out, &value_ty, value_temp);
        let bounds = self.label("bounds");
        let done = self.label("index_ok");
        out.push_str(&format!("    ldr x0, [x29, #{}]\n", -(index_temp as i64)));
        out.push_str("    cmp x0, #0\n");
        out.push_str(&format!("    b.lt {}\n", bounds));
        out.push_str(&format!("    ldr x9, [x29, #{}]\n", -(base_temp as i64)));
        out.push_str("    ldr x10, [x9, #-24]\n");
        out.push_str("    cmp x0, x10\n");
        out.push_str(&format!("    b.hs {}\n", bounds));
        if value_ty.is_heap() {
            // A borrowed heap value gains a second owner in the array:
            // retain it first, so the release of the old element below
            // cannot free the value being stored (`a[i] = a[i]`). The
            // retain call clobbers x0 (the index) and x9 (the base), so
            // both are reloaded from their temps afterwards.
            if self.owned_heap_type(value).is_none() {
                out.push_str(&format!(
                    "    ldr x0, [x29, #{}]\n    bl ___nexa_retain\n",
                    -(value_temp as i64)
                ));
                out.push_str(&format!("    ldr x0, [x29, #{}]\n", -(index_temp as i64)));
                out.push_str(&format!("    ldr x9, [x29, #{}]\n", -(base_temp as i64)));
            }
            // Release the old element. The release call clobbers x0 and
            // x9 too, so they are reloaded from their temps again.
            out.push_str("    ldr x0, [x9, x0, lsl #3]\n");
            self.emit_release_x0(&value_ty, out);
            out.push_str(&format!("    ldr x0, [x29, #{}]\n", -(index_temp as i64)));
            out.push_str(&format!("    ldr x9, [x29, #{}]\n", -(base_temp as i64)));
        }
        if value_ty == Type::Float {
            out.push_str(&format!("    ldr d0, [x29, #{}]\n", -(value_temp as i64)));
            out.push_str("    str d0, [x9, x0, lsl #3]\n");
        } else {
            out.push_str(&format!("    ldr x11, [x29, #{}]\n", -(value_temp as i64)));
            out.push_str("    str x11, [x9, x0, lsl #3]\n");
        }
        out.push_str(&format!("    b {}\n", done));
        out.push_str(&format!("{}:\n", bounds));
        self.emit_runtime_error(out, ".Lerr_index", span);
        out.push_str(&format!("{}:\n", done));
    }

    fn try_gen_self_assign(&mut self, slot: usize, value: &Expr, out: &mut String) -> bool {
        let slot_ty = self.analyzed.slot_types.get(slot);
        if slot_ty != Some(&Type::Int)
            && slot_ty != Some(&Type::Float)
            && slot_ty != Some(&Type::String)
        {
            return false;
        }
        let is_float = slot_ty == Some(&Type::Float);
        let Expr::Binary { left, op, right, .. } = value else {
            return false;
        };
        if !matches!(op, BinaryOp::Add | BinaryOp::Sub) {
            return false;
        }
        let is_add = *op == BinaryOp::Add;
        let is_self = |e: &Expr, slot: usize, this: &GenCtx| -> bool {
            matches!(e, Expr::Variable { name } if this.binding(name.span) == slot)
        };
        // `x = x +/- e` or (for Add) `x = e + x`.
        let other = if is_self(left, slot, self) {
            right
        } else if is_add && is_self(right, slot, self) {
            left
        } else {
            return false;
        };
        if slot_ty == Some(&Type::String) {
            // Only `s = s + e` appends in place; `s = e + s` is a fresh
            // string. The helper appends in place when the buffer is
            // uniquely owned and falls back to a fresh string otherwise.
            if !is_add || !is_self(left, slot, self) {
                return false;
            }
            self.gen_expr(other, 0, out);
            // x0 = the string to append. The slot address goes in x0's
            // place: move the append string to x1, load the slot address.
            // A fresh appendend temporary is stashed and released after
            // the append (the helper copies from it).
            let owned = self.owned_heap_type(other).is_some();
            if owned {
                out.push_str("    sub sp, sp, #16\n    str x0, [sp]\n");
            }
            out.push_str("    mov x1, x0\n");
            self.load_slot_address(slot, out);
            self.load_err_loc(out, value.span());
            out.push_str("    bl ___nexa_str_append\n");
            if owned {
                out.push_str("    ldr x0, [sp]\n");
                self.emit_release_x0(&Type::String, out);
                out.push_str("    add sp, sp, #16\n");
            }
            return true;
        }
        if self.is_state_slot(slot) {
            // State lives in the global `___nexa_ui_state` array, not in
            // this frame: the peephole below addresses frame slots only.
            // Fall through to the generic path (`gen_expr` plus
            // `store_replacing`), which loads and stores state correctly.
            return false;
        }
        if is_float {
            return self.try_gen_float_self_assign(slot, is_add, other, out);
        }
        // Integer: operate in place. A register slot uses one `adds` /
        // `subs` (which sets the overflow flag); a stack slot goes
        // through x9. A negative constant flips the instruction.
        match const_eval(other) {
            Some(ConstVal::Int(c)) => {
                // `x = x + 0` is a no-op; anything else is one instruction.
                if c == 0 {
                    return true;
                }
                // Effective (instruction, magnitude); i64::MIN has no
                // positive magnitude, so it takes the register form.
                // Immediate form: a negative constant flips the
                // instruction and uses the magnitude. Register form: the
                // original instruction with the constant loaded. i64::MIN
                // has no positive magnitude, so it takes the register form.
                let (imm_instr, mag): (&str, i64) = if is_add {
                    if c >= 0 { ("adds", c) } else { ("subs", c.wrapping_neg()) }
                } else if c >= 0 {
                    ("subs", c)
                } else {
                    ("adds", c.wrapping_neg())
                };
                let reg_instr = if is_add { "adds" } else { "subs" };
                let use_imm = c != i64::MIN && (0..=4095).contains(&mag);
                if let Some(reg) = self.slot_reg(slot) {
                    if use_imm {
                        out.push_str(&format!("    {} {}, {}, #{}\n", imm_instr, reg, reg, mag));
                    } else {
                        emit_mov_imm(out, "x9", c);
                        out.push_str(&format!("    {} {}, {}, x9\n", reg_instr, reg, reg));
                    }
                    self.emit_overflow_trap(out, value.span());
                } else {
                    let off = self.offset(slot);
                    out.push_str(&format!("    ldr x9, [x29, #{}]\n", -(off as i64)));
                    if use_imm {
                        out.push_str(&format!("    {} x9, x9, #{}\n", imm_instr, mag));
                    } else {
                        emit_mov_imm(out, "x10", c);
                        out.push_str(&format!("    {} x9, x9, x10\n", reg_instr));
                    }
                    self.emit_overflow_trap(out, value.span());
                    out.push_str(&format!("    str x9, [x29, #{}]\n", -(off as i64)));
                }
                true
            }
            _ => {
                self.gen_expr(other, 0, out);
                let instr = if is_add { "adds" } else { "subs" };
                if let Some(reg) = self.slot_reg(slot) {
                    out.push_str(&format!("    {} {}, {}, x0\n", instr, reg, reg));
                    self.emit_overflow_trap(out, value.span());
                } else {
                    let off = self.offset(slot);
                    out.push_str(&format!("    ldr x9, [x29, #{}]\n", -(off as i64)));
                    out.push_str(&format!("    {} x9, x9, x0\n", instr));
                    self.emit_overflow_trap(out, value.span());
                    out.push_str(&format!("    str x9, [x29, #{}]\n", -(off as i64)));
                }
                true
            }
        }
    }

    /// The address of a slot, for `___nexa_str_append` (which takes the
    /// slot address). A register slot has no address, so this is only
    /// used for string slots, which are never register-allocated.
    fn load_slot_address(&self, slot: usize, out: &mut String) {
        if self.is_state_slot(slot) {
            out.push_str("    adrp x0, ___nexa_ui_state@PAGE\n    add x0, x0, ___nexa_ui_state@PAGEOFF\n");
            out.push_str(&format!("    add x0, x0, #{}\n", slot * 8));
        } else {
            out.push_str(&format!("    sub x0, x29, #{}\n", self.offset(slot)));
        }
    }

    /// Field assignment: `p.x = v`. The base is evaluated into a temp at
    /// depth (so it survives the value), the value is evaluated at
    /// depth + 1, a borrowed heap value is retained first, the field's old
    /// heap value is released, and the new value is stored. The base
    /// variable need not be mutable: the struct is a heap object, so the
    /// assignment mutates the object, not the binding.
    fn gen_field_assign(&mut self, target: &Expr, value: &Expr, depth: usize, out: &mut String) {
        let Expr::Field { base, field, .. } = target else {
            unreachable!("gen_field_assign is only called on a Field target")
        };
        let base_ty = self.gen_expr(base, depth, out);
        let (field_index, field_ty) = self.field_info(&base_ty, &field.name);
        let off = 8 * field_index;
        // The base pointer goes in a temp at depth; the value is evaluated
        // at depth + 1 so its temps do not collide with it.
        let temp = self.temp_offset(depth);
        out.push_str(&format!("    str x0, [x29, #{}]\n", -(temp as i64)));
        let value_ty = self.gen_expr(value, depth + 1, out);
        debug_assert_eq!(value_ty, field_ty);
        if value_ty.is_heap()
            && self.owned_heap_type(value).is_none()
        {
            out.push_str("    str x0, [sp, #-16]!\n    bl ___nexa_retain\n    ldr x0, [sp], #16\n");
        }
        out.push_str(&format!("    ldr x9, [x29, #{}]\n", -(temp as i64)));
        if field_ty.is_heap() {
            // Save the new value (in x0) across the release of the old
            // field value.
            out.push_str("    str x0, [sp, #-16]!\n");
            out.push_str(&format!("    ldr x0, [x9, #{}]\n", off));
            self.emit_release_x0(&field_ty, out);
            out.push_str("    ldr x0, [sp], #16\n");
        }
        if field_ty == Type::Float {
            out.push_str(&format!("    str d0, [x9, #{}]\n", off));
        } else {
            out.push_str(&format!("    str x0, [x9, #{}]\n", off));
        }
    }

    /// Float half of the self-assign peephole: `x = x +/- e` becomes a
    /// load, one `fadd`/`fsub`, and a store. Unlike the integer case,
    /// `x + 0.0` is never skipped: it flips the sign of `-0.0`. When the
    /// variable lives in a register, the operation runs on the register
    /// directly (one instruction, no load/store).
    fn try_gen_float_self_assign(
        &mut self,
        slot: usize,
        is_add: bool,
        other: &Expr,
        out: &mut String,
    ) -> bool {
        let instr = if is_add { "fadd" } else { "fsub" };
        if let Some(reg) = self.slot_reg(slot) {
            match const_eval(other) {
                Some(ConstVal::Float(c)) => {
                    let label = self.label("float");
                    self.floats.push((label.clone(), c.to_bits()));
                    out.push_str(&format!(
                        "    adrp x9, {}@PAGE\n    ldr d1, [x9, {}@PAGEOFF]\n    {} {}, {}, d1\n",
                        label, label, instr, reg, reg
                    ));
                    true
                }
                _ => {
                    self.gen_expr(other, 0, out);
                    out.push_str(&format!("    {} {}, {}, d0\n", instr, reg, reg));
                    true
                }
            }
        } else {
            let off = self.offset(slot);
            match const_eval(other) {
                Some(ConstVal::Float(c)) => {
                    let label = self.label("float");
                    self.floats.push((label.clone(), c.to_bits()));
                    out.push_str(&format!(
                        "    ldr d0, [x29, #{}]\n    adrp x9, {}@PAGE\n    ldr d1, [x9, {}@PAGEOFF]\n    {} d0, d0, d1\n    str d0, [x29, #{}]\n",
                        -(off as i64), label, label, instr, -(off as i64)
                    ));
                    true
                }
                _ => {
                    self.gen_expr(other, 0, out);
                    if is_add {
                        out.push_str(&format!(
                            "    ldr d1, [x29, #{}]\n    fadd d0, d1, d0\n    str d0, [x29, #{}]\n",
                            -(off as i64),
                            -(off as i64)
                        ));
                    } else {
                        out.push_str(&format!(
                            "    ldr d1, [x29, #{}]\n    fsub d0, d1, d0\n    str d0, [x29, #{}]\n",
                            -(off as i64),
                            -(off as i64)
                        ));
                    }
                    true
                }
            }
        }
    }

    /// Emit a comparison of two integer/boolean values and set the flags
    /// for `op` (left vs right). Both operands are evaluated; the left
    /// goes through a temp slot.
    fn gen_int_cmp(
        &mut self,
        left: &Expr,
        op: BinaryOp,
        right: &Expr,
        depth: usize,
        out: &mut String,
    ) -> BinaryOp {
        let left_ty = self.gen_expr(left, depth, out);
        let temp = self.temp_offset(depth);
        store_temp(out, &left_ty, temp);
        self.gen_expr(right, depth + 1, out);
        out.push_str(&format!("    ldr x1, [x29, #{}]\n", -(temp as i64)));
        out.push_str("    cmp x1, x0\n");
        op
    }

    /// Emit a conditional jump to `label` when `expr` evaluates to
    /// `jump_when`. Integer comparisons jump directly off the flags
    /// instead of materializing a 0/1 in x0 first.
    fn gen_branch(
        &mut self,
        expr: &Expr,
        label: &str,
        jump_when: bool,
        depth: usize,
        out: &mut String,
    ) {
        if let Some(ConstVal::Bool(b)) = const_eval(expr) {
            if b == jump_when {
                out.push_str(&format!("    b {}\n", label));
            }
            return;
        }
        match expr {
            Expr::Unary {
                op: UnaryOp::Not,
                expr: inner,
                ..
            } => {
                self.gen_branch(inner, label, !jump_when, depth, out);
            }
            Expr::Binary { left, op, right, .. }
                if matches!(
                    op,
                    BinaryOp::Equal
                        | BinaryOp::NotEqual
                        | BinaryOp::Less
                        | BinaryOp::LessEq
                        | BinaryOp::Greater
                        | BinaryOp::GreaterEq
                ) && (self.expr_type(left) == Type::Int
                    || self.expr_type(left) == Type::Bool) =>
            {
                let eff = self.gen_int_cmp(left, *op, right, depth, out);
                let jmp = match (eff, jump_when) {
                    (BinaryOp::Equal, true) => "b.eq",
                    (BinaryOp::Equal, false) => "b.ne",
                    (BinaryOp::NotEqual, true) => "b.ne",
                    (BinaryOp::NotEqual, false) => "b.eq",
                    (BinaryOp::Less, true) => "b.lt",
                    (BinaryOp::Less, false) => "b.ge",
                    (BinaryOp::LessEq, true) => "b.le",
                    (BinaryOp::LessEq, false) => "b.gt",
                    (BinaryOp::Greater, true) => "b.gt",
                    (BinaryOp::Greater, false) => "b.le",
                    (BinaryOp::GreaterEq, true) => "b.ge",
                    (BinaryOp::GreaterEq, false) => "b.lt",
                    _ => unreachable!(),
                };
                out.push_str(&format!("    {} {}\n", jmp, label));
            }
            Expr::Binary {
                left,
                op: BinaryOp::And,
                right,
                ..
            } => {
                if jump_when {
                    let next = self.label("and_next");
                    self.gen_branch(left, &next, false, depth, out);
                    self.gen_branch(right, label, true, depth, out);
                    out.push_str(&format!("{}:\n", next));
                } else {
                    self.gen_branch(left, label, false, depth, out);
                    self.gen_branch(right, label, false, depth, out);
                }
            }
            Expr::Binary {
                left,
                op: BinaryOp::Or,
                right,
                ..
            } => {
                if jump_when {
                    self.gen_branch(left, label, true, depth, out);
                    self.gen_branch(right, label, true, depth, out);
                } else {
                    let next = self.label("or_next");
                    self.gen_branch(left, &next, true, depth, out);
                    self.gen_branch(right, label, false, depth, out);
                    out.push_str(&format!("{}:\n", next));
                }
            }
            _ => {
                self.gen_expr(expr, depth, out);
                out.push_str("    cmp x0, #0\n");
                out.push_str(&format!(
                    "    {} {}\n",
                    if jump_when { "b.ne" } else { "b.eq" },
                    label
                ));
            }
        }
    }

    fn intern_string(&mut self, value: &str) -> String {
        let label = self.label("str");
        self.strings.push((label.clone(), value.to_string()));
        label
    }

    /// Evaluate an expression into the stack temp at `depth`.
    fn eval_to_temp(&mut self, expr: &Expr, depth: usize, out: &mut String) -> Type {
        let ty = self.gen_expr(expr, depth, out);
        let temp = self.temp_offset(depth);
        store_temp(out, &ty, temp);
        ty
    }

    /// Print a static string with the headless snapshot printer (a
    /// no-op in the windowed backend, which prints nothing to stdout).
    fn print_static(&mut self, value: &str, out: &mut String) {
        let label = self.intern_string(value);
        out.push_str(&format!(
            "    adrp x0, {}@PAGE\n    add x0, x0, {}@PAGEOFF\n    bl _nexa_ui_print_str\n",
            label, label
        ));
    }

    /// Evaluate an expression and print its value with the runtime helper
    /// matching its type (a no-op in the windowed backend, which prints
    /// nothing to stdout).
    /// Print one enum value (pointer in x0) in the UI snapshot:
    /// `Shape.Circle(2.0)`, recursively for nested enum/struct
    /// payloads. The pointer is preserved on the stack across the
    /// piece prints.
    fn print_ui_enum_value(&mut self, ty: &Type, out: &mut String) {
        let (name, args) = match ty {
            Type::Enum(name, args) => (name.clone(), args.clone()),
            _ => unreachable!("UI enum print for a non-enum type"),
        };
        let def = self.analyzed.enums[&name].instantiated(&args);
        out.push_str("    str x0, [sp, #-16]!\n");
        let done = self.label("ui_enum_done");
        for (tag, variant) in def.variants.iter().enumerate() {
            let next = self.label("ui_enum_next");
            out.push_str(&format!(
                "    ldr x9, [sp]\n    ldr x9, [x9]\n    cmp x9, #{}\n    b.ne {}\n",
                tag, next
            ));
            let head = if variant.payload.is_empty() {
                format!("{}.{}", name, variant.name)
            } else {
                format!("{}.{}(", name, variant.name)
            };
            let head_lbl = self.intern_string(&head);
            out.push_str(&format!(
                "    adrp x0, {}@PAGE\n    add x0, x0, {}@PAGEOFF\n    bl _nexa_ui_print_str\n",
                head_lbl, head_lbl
            ));
            for (i, payload_ty) in variant.payload.iter().enumerate() {
                if i > 0 {
                    self.print_static(", ", out);
                }
                let off = 8 + 8 * i;
                if *payload_ty == Type::Float {
                    out.push_str(&format!("    ldr x9, [sp]\n    ldr d0, [x9, #{}]\n", off));
                } else {
                    out.push_str(&format!("    ldr x9, [sp]\n    ldr x0, [x9, #{}]\n", off));
                }
                self.print_ui_payload_value(payload_ty, out);
            }
            if !variant.payload.is_empty() {
                self.print_static(")", out);
            }
            out.push_str(&format!("    b {}\n{}:\n", done, next));
        }
        out.push_str(&format!("{}:\n    add sp, sp, #16\n", done));
    }

    /// Print one payload value (x0, or d0 for Float) in the UI
    /// snapshot.
    fn print_ui_payload_value(&mut self, ty: &Type, out: &mut String) {
        match ty {
            Type::Float => out.push_str("    bl _nexa_ui_print_float\n"),
            Type::String => out.push_str("    bl _nexa_ui_print_str\n"),
            Type::Bool => out.push_str("    bl _nexa_ui_print_bool\n"),
            Type::Enum(_, _) => self.print_ui_enum_value(ty, out),
            Type::Struct(name) => {
                let def = self.analyzed.structs[name].clone();
                out.push_str("    str x0, [sp, #-16]!\n");
                self.print_static(&format!("{}{{", name), out);
                for (i, (field_name, field_ty)) in def.fields.iter().enumerate() {
                    if i > 0 {
                        self.print_static(", ", out);
                    }
                    self.print_static(&format!("{}: ", field_name), out);
                    let off = 8 * i;
                    if *field_ty == Type::Float {
                        out.push_str(&format!("    ldr x9, [sp]\n    ldr d0, [x9, #{}]\n", off));
                    } else {
                        out.push_str(&format!("    ldr x9, [sp]\n    ldr x0, [x9, #{}]\n", off));
                    }
                    self.print_ui_payload_value(field_ty, out);
                }
                self.print_static("}", out);
                out.push_str("    add sp, sp, #16\n");
            }
            Type::Array(_) => self.print_static("[...]", out),
            _ => out.push_str("    bl _nexa_ui_print_int\n"),
        }
    }


    /// Append one enum value (pointer in x0) to the piecewise Text
    /// buffer: `Shape.Circle(2.0)`, recursively for nested
    /// enum/struct payloads. The pointer is preserved on the stack
    /// across the piece appends.
    fn text_ui_enum_value(&mut self, ty: &Type, out: &mut String) {
        let (name, args) = match ty {
            Type::Enum(name, args) => (name.clone(), args.clone()),
            _ => unreachable!("UI enum text for a non-enum type"),
        };
        let def = self.analyzed.enums[&name].instantiated(&args);
        out.push_str("    str x0, [sp, #-16]!\n");
        let done = self.label("ui_text_enum_done");
        for (tag, variant) in def.variants.iter().enumerate() {
            let next = self.label("ui_text_enum_next");
            out.push_str(&format!(
                "    ldr x9, [sp]\n    ldr x9, [x9]\n    cmp x9, #{}\n    b.ne {}\n",
                tag, next
            ));
            let head = if variant.payload.is_empty() {
                format!("{}.{}", name, variant.name)
            } else {
                format!("{}.{}(", name, variant.name)
            };
            let head_lbl = self.intern_string(&head);
            out.push_str(&format!(
                "    adrp x0, {}@PAGE\n    add x0, x0, {}@PAGEOFF\n    bl _nexa_ui_text_append_str\n",
                head_lbl, head_lbl
            ));
            for (i, payload_ty) in variant.payload.iter().enumerate() {
                if i > 0 {
                    let sep = self.intern_string(", ");
                    out.push_str(&format!(
                        "    adrp x0, {}@PAGE\n    add x0, x0, {}@PAGEOFF\n    bl _nexa_ui_text_append_str\n",
                        sep, sep
                    ));
                }
                let off = 8 + 8 * i;
                if *payload_ty == Type::Float {
                    out.push_str(&format!(
                        "    ldr x9, [sp]\n    ldr d0, [x9, #{}]\n    bl _nexa_ui_text_append_float\n",
                        off
                    ));
                } else {
                    out.push_str(&format!("    ldr x9, [sp]\n    ldr x0, [x9, #{}]\n", off));
                    self.text_ui_payload_value(payload_ty, out);
                }
            }
            if !variant.payload.is_empty() {
                let close = self.intern_string(")");
                out.push_str(&format!(
                    "    adrp x0, {}@PAGE\n    add x0, x0, {}@PAGEOFF\n    bl _nexa_ui_text_append_str\n",
                    close, close
                ));
            }
            out.push_str(&format!("    b {}\n{}:\n", done, next));
        }
        out.push_str(&format!("{}:\n    add sp, sp, #16\n", done));
    }

    /// Append one payload value (x0, or d0 for Float) to the
    /// piecewise Text buffer.
    fn text_ui_payload_value(&mut self, ty: &Type, out: &mut String) {
        match ty {
            Type::Float => out.push_str("    bl _nexa_ui_text_append_float\n"),
            Type::String => out.push_str("    bl _nexa_ui_text_append_str\n"),
            Type::Bool => out.push_str("    bl _nexa_ui_text_append_bool\n"),
            Type::Enum(_, _) => self.text_ui_enum_value(ty, out),
            Type::Struct(name) => {
                let def = self.analyzed.structs[name].clone();
                out.push_str("    str x0, [sp, #-16]!\n");
                let open = self.intern_string(&format!("{}{{", name));
                out.push_str(&format!(
                    "    adrp x0, {}@PAGE\n    add x0, x0, {}@PAGEOFF\n    bl _nexa_ui_text_append_str\n",
                    open, open
                ));
                for (i, (field_name, field_ty)) in def.fields.iter().enumerate() {
                    if i > 0 {
                        let sep = self.intern_string(", ");
                        out.push_str(&format!(
                            "    adrp x0, {}@PAGE\n    add x0, x0, {}@PAGEOFF\n    bl _nexa_ui_text_append_str\n",
                            sep, sep
                        ));
                    }
                    let field_lbl = self.intern_string(&format!("{}: ", field_name));
                    out.push_str(&format!(
                        "    adrp x0, {}@PAGE\n    add x0, x0, {}@PAGEOFF\n    bl _nexa_ui_text_append_str\n",
                        field_lbl, field_lbl
                    ));
                    let off = 8 * i;
                    if *field_ty == Type::Float {
                        out.push_str(&format!(
                            "    ldr x9, [sp]\n    ldr d0, [x9, #{}]\n    bl _nexa_ui_text_append_float\n",
                            off
                        ));
                    } else {
                        out.push_str(&format!("    ldr x9, [sp]\n    ldr x0, [x9, #{}]\n", off));
                        self.text_ui_payload_value(field_ty, out);
                    }
                }
                let close = self.intern_string("}");
                out.push_str(&format!(
                    "    adrp x0, {}@PAGE\n    add x0, x0, {}@PAGEOFF\n    bl _nexa_ui_text_append_str\n",
                    close, close
                ));
                out.push_str("    add sp, sp, #16\n");
            }
            Type::Array(_) => {
                let dots = self.intern_string("[...]");
                out.push_str(&format!(
                    "    adrp x0, {}@PAGE\n    add x0, x0, {}@PAGEOFF\n    bl _nexa_ui_text_append_str\n",
                    dots, dots
                ));
            }
            _ => out.push_str("    bl _nexa_ui_text_append_int\n"),
        }
    }

    fn print_expr_value(&mut self, expr: &Expr, out: &mut String) {
        let ty = self.gen_expr(expr, 0, out);
        match &ty {
            Type::Float => out.push_str("    bl _nexa_ui_print_float\n"),
            Type::String => out.push_str("    bl _nexa_ui_print_str\n"),
            Type::Bool => out.push_str("    bl _nexa_ui_print_bool\n"),
            Type::Enum(_, _) => {
                if self.owned_heap_type(expr).is_some() {
                    // An owned temporary printed in the snapshot is
                    // released after printing, so re-renders do not
                    // leak it.
                    out.push_str("    str x0, [sp, #-16]!\n");
                    self.print_ui_enum_value(&ty, out);
                    out.push_str("    ldr x0, [sp], #16\n");
                    self.emit_release_x0(&ty, out);
                } else {
                    self.print_ui_enum_value(&ty, out);
                }
            }
            _ => out.push_str("    bl _nexa_ui_print_int\n"),
        }
    }

    fn print_indent(&mut self, depth: usize, out: &mut String) {
        out.push_str(&format!(
            "    mov w0, #{}\n    bl _nexa_ui_indent\n",
            depth
        ));
    }

    /// Emit a handler function pointer into `reg`, or zero when there is
    /// no handler.
    fn emit_handler_ptr(
        &self,
        handler_indices: &HashMap<Span, usize>,
        span: Option<Span>,
        reg: &str,
        out: &mut String,
    ) {
        match span.and_then(|span| handler_indices.get(&span)) {
            Some(index) => out.push_str(&format!(
                "    adrp {}, ___nexa_ui_handler_{}@PAGE\n    add {}, {}, ___nexa_ui_handler_{}@PAGEOFF\n",
                reg, index, reg, reg, index
            )),
            None => out.push_str(&format!("    mov {}, #0\n", reg)),
        }
    }

    fn gen_ui_handler(&mut self, info: &UiHandlerInfo, index: usize, out: &mut String) {
        out.push_str(&format!("___nexa_ui_handler_{}:\n", index));
        // Registers this handler's slots use (parameter included).
        let mut slots = self.slots_in_stmts(&info.body.statements);
        if let Some((param, _)) = &info.param {
            slots.insert(self.binding(param.span));
        }
        let (int_regs_used, float_regs_used) = self.regs_for_slots(&slots);
        self.current_int_regs = int_regs_used.clone();
        self.current_float_regs = float_regs_used.clone();
        Self::push_callee_saved(&int_regs_used, &float_regs_used, out);
        out.push_str("    stp x29, x30, [sp, #-16]!\n    mov x29, sp\n");
        out.push_str(&format!("    sub sp, sp, #{}\n", self.frame_size));
        self.zero_heap_frame_slots(&slots, out);
        self.zero_heap_regs(&slots, out);
        let mut owned_slots = Vec::new();
        if let Some((param, ty)) = &info.param {
            // The runtime passes the event value in x0 (string pointer or
            // 0/1 for a checkbox).
            let slot = self.binding(param.span);
            if ty.is_heap() {
                owned_slots.push(slot);
            }
            if let Some(reg) = self.slot_reg(slot) {
                if *ty == Type::Float {
                    // The value arrives in x0 as raw bits.
                    out.push_str(&format!("    fmov {}, x0\n", reg));
                } else {
                    out.push_str(&format!("    mov {}, x0\n", reg));
                }
            } else {
                let off = self.offset(slot);
                out.push_str(&format!("    str x0, [x29, #{}]\n", -(off as i64)));
            }
        }
        let ret_label = format!("___nexa_ui_handler_{}_ret", index);
        self.return_label = Some(ret_label.clone());
        for stmt in &info.body.statements {
            self.gen_stmt(stmt, 0, out);
        }
        // A bare `return` in a handler jumps here. Free the heap values
        // this handler owns: its string/struct/array parameter (a value handed
        // in from the UI) and its string/struct/array locals. State slots
        // persist across handlers and are never released here. Handlers
        // never return a value, and the caller ignores x0.
        out.push_str(&format!("{}:\n", ret_label));
        owned_slots.extend(self.owned_slots_in_stmts(&info.body.statements));
        self.release_owned_slots(&owned_slots, out);
        out.push_str(&format!("    add sp, sp, #{}\n", self.frame_size));
        out.push_str("    ldp x29, x30, [sp], #16\n");
        Self::pop_callee_saved(&int_regs_used, &float_regs_used, out);
        out.push_str("    ret\n");
        self.return_label = None;
        self.current_int_regs = Vec::new();
        self.current_float_regs = Vec::new();
    }

    /// All binding slots referenced by these UI items (declarations and
    /// every variable read in an expression), including nested layouts.
    /// Handler bodies are separate functions and are NOT descended into;
    /// a nested ForEach contributes only its array expression, since its
    /// template is a separate function with its own slots.
    fn slots_in_ui_items(&self, items: &[UiItem]) -> HashSet<usize> {
        let mut slots = HashSet::new();
        for item in items {
            self.slots_in_ui_item(item, &mut slots);
        }
        slots
    }

    fn slots_in_ui_item(&self, item: &UiItem, slots: &mut HashSet<usize>) {
        match item {
            UiItem::Property(prop) => {
                for arg in &prop.args {
                    self.slots_in_expr(arg, slots);
                }
            }
            UiItem::Component(comp) => self.slots_in_ui_component(comp, slots),
            UiItem::EventHandler(_) | UiItem::ChangeHandler(_) => {}
        }
    }

    fn slots_in_ui_component(&self, comp: &UiComponent, slots: &mut HashSet<usize>) {
        match comp {
            UiComponent::Layout { items, .. } => {
                for item in items {
                    self.slots_in_ui_item(item, slots);
                }
            }
            UiComponent::Text { value, props, .. } => {
                self.slots_in_expr(value, slots);
                for prop in props {
                    for arg in &prop.args {
                        self.slots_in_expr(arg, slots);
                    }
                }
            }
            UiComponent::Image { source: value, .. } => {
                self.slots_in_expr(value, slots);
            }
            UiComponent::Button { label, props, .. } => {
                self.slots_in_expr(label, slots);
                for prop in props {
                    for arg in &prop.args {
                        self.slots_in_expr(arg, slots);
                    }
                }
            }
            UiComponent::TextField { bound, .. } => {
                self.slots_in_expr(bound, slots);
            }
            UiComponent::Checkbox { label, bound, .. } => {
                if let Some(label) = label {
                    self.slots_in_expr(label, slots);
                }
                self.slots_in_expr(bound, slots);
            }
            UiComponent::Spacer { .. } | UiComponent::Divider { .. } => {}
            UiComponent::ForEach { items, .. } => {
                self.slots_in_expr(items, slots);
            }
            UiComponent::If {
                cond,
                then_items,
                else_items,
                ..
            } => {
                self.slots_in_expr(cond, slots);
                for item in then_items.iter().chain(else_items.iter()) {
                    self.slots_in_ui_item(item, slots);
                }
            }
            UiComponent::Tabs { bound, labels, .. } => {
                self.slots_in_expr(bound, slots);
                self.slots_in_expr(labels, slots);
            }
        }
    }

    /// One ForEach template body, emitted as its own function (like an
    /// event handler). The runtime calls it once per element with the
    /// element in x0 and its index in x1. Both are stored into the
    /// global state array with plain moves — never retained or released,
    /// because the array owns them. The template owns no heap values, so
    /// there is no release step on return.
    fn gen_ui_foreach_body(
        &mut self,
        info: &UiForeachInfo,
        index: usize,
        handler_indices: &HashMap<Span, usize>,
        foreach_indices: &HashMap<Span, usize>,
        out: &mut String,
    ) {
        out.push_str(&format!("___nexa_ui_foreach_body_{}:\n", index));
        // Registers this template's slots use (item and index included).
        let mut slots = self.slots_in_ui_items(info.template);
        slots.insert(self.binding(info.item.span));
        slots.insert(self.binding(info.index.span));
        let (int_regs_used, float_regs_used) = self.regs_for_slots(&slots);
        self.current_int_regs = int_regs_used.clone();
        self.current_float_regs = float_regs_used.clone();
        Self::push_callee_saved(&int_regs_used, &float_regs_used, out);
        out.push_str("    stp x29, x30, [sp, #-16]!\n    mov x29, sp\n");
        out.push_str(&format!("    sub sp, sp, #{}\n", self.frame_size));
        self.zero_heap_frame_slots(&slots, out);
        self.zero_heap_regs(&slots, out);
        let elem_ty = match self.expr_type(info.items) {
            Type::Array(elem) => *elem,
            _ => unreachable!("ForEach items checked to be an array by semantics"),
        };
        for (param, arg, ty) in [
            (info.item, "x0", elem_ty),
            (info.index, "x1", Type::Int),
        ] {
            let slot = self.binding(param.span);
            if self.is_state_slot(slot) {
                // The value arrives as raw bits in the argument register;
                // the state array holds 8-byte slots, so a plain store
                // of the register is correct for every type, Float
                // included.
                out.push_str("    adrp x9, ___nexa_ui_state@PAGE\n    add x9, x9, ___nexa_ui_state@PAGEOFF\n");
                out.push_str(&format!("    str {}, [x9, #{}]\n", arg, slot * 8));
            } else if let Some(reg) = self.slot_reg(slot) {
                if ty == Type::Float {
                    // The value arrives in the int register as raw bits.
                    out.push_str(&format!("    fmov {}, {}\n", reg, arg));
                } else {
                    out.push_str(&format!("    mov {}, {}\n", reg, arg));
                }
            } else {
                let off = self.offset(slot);
                out.push_str(&format!("    str {}, [x29, #{}]\n", arg, -(off as i64)));
            }
        }
        self.gen_ui_items(
            info.template,
            info.depth,
            handler_indices,
            foreach_indices,
            Some((
                self.binding(info.item.span),
                self.binding(info.index.span),
            )),
            out,
        );
        out.push_str(&format!("    add sp, sp, #{}\n", self.frame_size));
        out.push_str("    ldp x29, x30, [sp], #16\n");
        Self::pop_callee_saved(&int_regs_used, &float_regs_used, out);
        out.push_str("    ret\n");
        self.current_int_regs = Vec::new();
        self.current_float_regs = Vec::new();
    }

    /// The render function: prints the snapshot (headless backend) and
    /// creates/updates the native widgets (windowed backend) in one pass.
    fn gen_ui_render(
        &mut self,
        app: &UiApp,
        handler_indices: &HashMap<Span, usize>,
        foreach_indices: &HashMap<Span, usize>,
        foreach_ctx: Option<(usize, usize)>,
        out: &mut String,
    ) {
        out.push_str("___nexa_ui_render:\n");
        out.push_str("    stp x29, x30, [sp, #-16]!\n    mov x29, sp\n");
        out.push_str(&format!("    sub sp, sp, #{}\n", self.frame_size));
        out.push_str("    bl _nexa_ui_begin_render\n");
        if let Some(window) = &app.window {
            self.gen_ui_window(app, window, handler_indices, foreach_indices, foreach_ctx, out);
        }
        out.push_str("    mov w0, #0\n");
        out.push_str(&format!("    add sp, sp, #{}\n", self.frame_size));
        out.push_str("    ldp x29, x30, [sp], #16\n    ret\n");
    }

    fn gen_ui_window(
        &mut self,
        app: &UiApp,
        window: &UiWindow,
        handler_indices: &HashMap<Span, usize>,
        foreach_indices: &HashMap<Span, usize>,
        foreach_ctx: Option<(usize, usize)>,
        out: &mut String,
    ) {
        let title_prop = window.items.iter().find_map(|item| match item {
            UiItem::Property(prop) if prop.name.name == "title" => Some(prop),
            _ => None,
        });
        let size_prop = window.items.iter().find_map(|item| match item {
            UiItem::Property(prop) if prop.name.name == "size" => Some(prop),
            _ => None,
        });

        self.print_indent(0, out);
        self.print_static("Window ", out);
        match title_prop {
            Some(prop) => self.print_expr_value(&prop.args[0], out),
            None => self.print_static(&app.name, out),
        }
        self.print_static(" size=", out);
        match size_prop {
            Some(prop) => {
                self.print_expr_value(&prop.args[0], out);
                self.print_static("x", out);
                self.print_expr_value(&prop.args[1], out);
            }
            None => {
                out.push_str("    mov w0, #800\n    bl _nexa_ui_print_int\n");
                self.print_static("x", out);
                out.push_str("    mov w0, #600\n    bl _nexa_ui_print_int\n");
            }
        }
        for item in &window.items {
            if let UiItem::Property(prop) = item {
                if prop.name.name == "title" || prop.name.name == "size" {
                    continue;
                }
                self.print_static(" ", out);
                self.print_static(&prop.name.name, out);
                self.print_static("=", out);
                self.print_expr_value(&prop.args[0], out);
            }
        }
        out.push_str("    bl _nexa_ui_print_nl\n");

        match title_prop {
            Some(prop) => {
                self.eval_to_temp(&prop.args[0], 0, out);
            }
            None => {
                let label = self.intern_string(&app.name);
                let temp = self.temp_offset(0);
                out.push_str(&format!(
                    "    adrp x0, {}@PAGE\n    add x0, x0, {}@PAGEOFF\n    str x0, [x29, #{}]\n",
                    label, label, -(temp as i64)
                ));
            }
        }
        match size_prop {
            Some(prop) => {
                self.eval_to_temp(&prop.args[0], 1, out);
                self.eval_to_temp(&prop.args[1], 2, out);
            }
            None => {
                for (depth, value) in [(1usize, 800i64), (2, 600)] {
                    let temp = self.temp_offset(depth);
                    emit_mov_imm(out, "x0", value);
                    out.push_str(&format!("    str x0, [x29, #{}]\n", -(temp as i64)));
                }
            }
        }
        out.push_str(&format!(
            "    ldr x0, [x29, #{}]\n",
            -(self.temp_offset(0) as i64)
        ));
        out.push_str(&format!(
            "    ldr x1, [x29, #{}]\n",
            -(self.temp_offset(1) as i64)
        ));
        out.push_str(&format!(
            "    ldr x2, [x29, #{}]\n",
            -(self.temp_offset(2) as i64)
        ));
        out.push_str("    bl _nexa_ui_window\n");

        for item in &window.items {
            if let UiItem::Property(prop) = item {
                if prop.name.name == "title" || prop.name.name == "size" {
                    continue;
                }
                self.gen_ui_prop_call(prop, out);
            }
        }
        self.gen_ui_items(&window.items, 1, handler_indices, foreach_indices, foreach_ctx, out);
    }

    /// Snapshot-print ` name=value` for each prop (headless backend).
    fn print_ui_props(&mut self, props: &[UiProperty], out: &mut String) {
        for prop in props {
            if prop.args.is_empty() {
                continue;
            }
            self.print_static(" ", out);
            self.print_static(&prop.name.name, out);
            self.print_static("=", out);
            self.print_expr_value(&prop.args[0], out);
        }
    }

    fn gen_ui_prop_call(&mut self, prop: &UiProperty, out: &mut String) {
        if prop.args.is_empty() {
            return;
        }
        let name_label = self.intern_string(&prop.name.name);
        let ty = self.eval_to_temp(&prop.args[0], 0, out);
        out.push_str(&format!(
            "    adrp x0, {}@PAGE\n    add x0, x0, {}@PAGEOFF\n",
            name_label, name_label
        ));
        let temp = self.temp_offset(0);
        match ty {
            Type::Float => {
                out.push_str(&format!("    ldr d0, [x29, #{}]\n", -(temp as i64)));
                out.push_str("    bl _nexa_ui_prop_float\n");
            }
            Type::String => {
                out.push_str(&format!("    ldr x1, [x29, #{}]\n", -(temp as i64)));
                out.push_str("    bl _nexa_ui_prop_str\n");
            }
            Type::Bool => {
                out.push_str(&format!("    ldr x1, [x29, #{}]\n", -(temp as i64)));
                out.push_str("    bl _nexa_ui_prop_bool\n");
            }
            _ => {
                out.push_str(&format!("    ldr x1, [x29, #{}]\n", -(temp as i64)));
                out.push_str("    bl _nexa_ui_prop_int\n");
            }
        }
    }

    /// Emit one item inside a Window, layout or ForEach template.
    fn gen_ui_item(
        &mut self,
        item: &UiItem,
        depth: usize,
        handler_indices: &HashMap<Span, usize>,
        foreach_indices: &HashMap<Span, usize>,
        foreach_ctx: Option<(usize, usize)>,
        out: &mut String,
    ) {
        match item {
            UiItem::Component(comp) => {
                self.gen_ui_component(comp, depth, handler_indices, foreach_indices, foreach_ctx, out)
            }
            _ => {}
        }
    }

    /// Emit a run of items (a Window's, a layout's or a template's
    /// children). Properties are handled by the enclosing component;
    /// bare handlers are rejected by semantics.
    fn gen_ui_items(
        &mut self,
        items: &[UiItem],
        depth: usize,
        handler_indices: &HashMap<Span, usize>,
        foreach_indices: &HashMap<Span, usize>,
        foreach_ctx: Option<(usize, usize)>,
        out: &mut String,
    ) {
        for item in items {
            self.gen_ui_item(item, depth, handler_indices, foreach_indices, foreach_ctx, out);
        }
    }

    fn gen_ui_component(
        &mut self,
        comp: &UiComponent,
        depth: usize,
        handler_indices: &HashMap<Span, usize>,
        foreach_indices: &HashMap<Span, usize>,
        foreach_ctx: Option<(usize, usize)>,
        out: &mut String,
    ) {
        match comp {
            UiComponent::Layout { kind, items, .. } => {
                let (kind_name, kind_id) = match kind {
                    LayoutKind::Column => ("Column", 0),
                    LayoutKind::Row => ("Row", 1),
                    LayoutKind::Container => ("Container", 2),
                    LayoutKind::Scroll => ("Scroll", 3),
                };
                self.print_indent(depth, out);
                self.print_static(kind_name, out);
                for item in items {
                    if let UiItem::Property(prop) = item {
                        self.print_static(" ", out);
                        self.print_static(&prop.name.name, out);
                        self.print_static("=", out);
                        self.print_expr_value(&prop.args[0], out);
                    }
                }
                out.push_str("    bl _nexa_ui_print_nl\n");
                out.push_str(&format!(
                    "    mov w0, #{}\n    bl _nexa_ui_begin_layout\n",
                    kind_id
                ));
                for item in items {
                    if let UiItem::Property(prop) = item {
                        self.gen_ui_prop_call(prop, out);
                    }
                }
                self.gen_ui_items(items, depth + 1, handler_indices, foreach_indices, foreach_ctx, out);
                out.push_str("    bl _nexa_ui_end_layout\n");
            }
            UiComponent::Text { value, props, .. } => {
                self.print_indent(depth, out);
                self.print_static("Text ", out);
                self.print_expr_value(value, out);
                self.print_ui_props(props, out);
                out.push_str("    bl _nexa_ui_print_nl\n");
                match self.expr_type(value) {
                    Type::Float => {
                        self.gen_expr(value, 0, out);
                        out.push_str("    bl _nexa_ui_text_float\n");
                    }
                    Type::String => {
                        self.gen_expr(value, 0, out);
                        if self.owned_heap_type(value).is_some() {
                            // A concatenation (or a value loaded out of a
                            // fresh container) rendered directly is a
                            // temporary: the runtime copies it, then it is
                            // released (every render would otherwise leak
                            // one string).
                            out.push_str(
                                "    str x0, [sp, #-16]!\n    bl _nexa_ui_text_str\n    ldr x0, [sp], #16\n    bl ___nexa_release\n",
                            );
                        } else {
                            out.push_str("    bl _nexa_ui_text_str\n");
                        }
                    }
                    Type::Bool => {
                        self.gen_expr(value, 0, out);
                        out.push_str("    bl _nexa_ui_text_bool\n");
                    }
                    Type::Enum(_, _) => {
                        // Render `Shape.Circle(2.0)` as text through
                        // the piecewise buffer (the default arm would
                        // print the pointer as int). An owned
                        // temporary is released after rendering.
                        let enum_ty = self.expr_type(value);
                        self.gen_expr(value, 0, out);
                        out.push_str("    str x0, [sp, #-16]!\n");
                        out.push_str("    bl _nexa_ui_text_begin\n");
                        out.push_str("    ldr x0, [sp]\n");
                        self.text_ui_enum_value(&enum_ty, out);
                        out.push_str("    bl _nexa_ui_text_end\n");
                        out.push_str("    ldr x0, [sp], #16\n");
                        if self.owned_heap_type(value).is_some() {
                            self.emit_release_x0(&enum_ty, out);
                        }
                    }
                    _ => {
                        self.gen_expr(value, 0, out);
                        out.push_str("    bl _nexa_ui_text_int\n");
                    }
                }
                for prop in props {
                    self.gen_ui_prop_call(prop, out);
                }
            }
            UiComponent::Button {
                label,
                handler,
                props,
                ..
            } => {
                self.print_indent(depth, out);
                self.print_static("Button ", out);
                self.print_expr_value(label, out);
                self.print_ui_props(props, out);
                out.push_str("    bl _nexa_ui_print_nl\n");
                let label_owns = self.owned_heap_type(label).is_some();
                self.gen_expr(label, 0, out);
                if label_owns {
                    out.push_str("    str x0, [sp, #-16]!\n");
                }
                let span = handler.as_ref().map(|h| h.span);
                self.emit_handler_ptr(handler_indices, span, "x1", out);
                match foreach_ctx {
                    Some((item_slot, index_slot)) => {
                        // Inside a ForEach template: the runtime
                        // captures this row's item/index (the slots
                        // hold the current element while the template
                        // runs) and restores them before the handler
                        // runs, so the handler acts on its own row.
                        emit_mov_imm(out, "x2", item_slot as i64);
                        emit_mov_imm(out, "x3", index_slot as i64);
                        out.push_str("    bl _nexa_ui_button_ctx\n");
                    }
                    None => {
                        out.push_str("    bl _nexa_ui_button\n");
                    }
                }
                if label_owns {
                    out.push_str("    ldr x0, [sp], #16\n    bl ___nexa_release\n");
                }
                for prop in props {
                    self.gen_ui_prop_call(prop, out);
                }
            }
            UiComponent::TextField { bound, handler, .. } => {
                self.print_indent(depth, out);
                self.print_static("TextField ", out);
                self.print_expr_value(bound, out);
                out.push_str("    bl _nexa_ui_print_nl\n");
                let key = match bound {
                    Expr::Variable { name } => name.name.clone(),
                    _ => String::new(),
                };
                let key_label = self.intern_string(&key);
                self.eval_to_temp(bound, 0, out);
                out.push_str(&format!(
                    "    adrp x0, {}@PAGE\n    add x0, x0, {}@PAGEOFF\n",
                    key_label, key_label
                ));
                out.push_str(&format!(
                    "    ldr x1, [x29, #{}]\n",
                    -(self.temp_offset(0) as i64)
                ));
                let span = handler.as_ref().map(|h| h.span);
                self.emit_handler_ptr(handler_indices, span, "x2", out);
                match foreach_ctx {
                    Some((item_slot, index_slot)) => {
                        // Inside a ForEach template: capture this row's
                        // item/index (see the Button arm).
                        emit_mov_imm(out, "x3", item_slot as i64);
                        emit_mov_imm(out, "x4", index_slot as i64);
                        out.push_str("    bl _nexa_ui_textfield_ctx\n");
                    }
                    None => {
                        out.push_str("    bl _nexa_ui_textfield\n");
                    }
                }
            }
            UiComponent::Checkbox {
                label,
                bound,
                handler,
                ..
            } => {
                self.print_indent(depth, out);
                self.print_static("Checkbox ", out);
                if let Some(label) = label {
                    self.print_expr_value(label, out);
                    self.print_static(" ", out);
                }
                self.print_expr_value(bound, out);
                out.push_str("    bl _nexa_ui_print_nl\n");
                // The key stays the bound variable's name: it is the
                // headless `toggle <key>` identity. The display label
                // is a separate argument; the one-argument form passes
                // the key itself, so it shows the variable name as
                // before.
                let (key, slot) = match bound {
                    Expr::Variable { name } => {
                        (name.name.clone(), self.binding(name.span))
                    }
                    _ => (String::new(), 0),
                };
                let key_label = self.intern_string(&key);
                // nexa_ui_checkbox(key, label, checked, handler,
                // state_slot): x0..x4. An owned label temporary is
                // stashed in the frame temp across the call and
                // released afterwards (the runtime copies what it
                // displays).
                let label_owns = label
                    .as_ref()
                    .map(|l| self.owned_heap_type(l).is_some())
                    .unwrap_or(false);
                if let Some(label) = label {
                    self.eval_to_temp(label, 0, out);
                    self.gen_expr(bound, 0, out);
                    out.push_str("    mov x2, x0\n");
                    out.push_str(&format!(
                        "    ldr x1, [x29, #{}]\n",
                        -(self.temp_offset(0) as i64)
                    ));
                } else {
                    self.eval_to_temp(bound, 0, out);
                    out.push_str(&format!(
                        "    ldr x2, [x29, #{}]\n",
                        -(self.temp_offset(0) as i64)
                    ));
                    out.push_str(&format!(
                        "    adrp x1, {}@PAGE\n    add x1, x1, {}@PAGEOFF\n",
                        key_label, key_label
                    ));
                }
                out.push_str(&format!(
                    "    adrp x0, {}@PAGE\n    add x0, x0, {}@PAGEOFF\n",
                    key_label, key_label
                ));
                let span = handler.as_ref().map(|h| h.span);
                self.emit_handler_ptr(handler_indices, span, "x3", out);
                emit_mov_imm(out, "x4", slot as i64);
                match foreach_ctx {
                    Some((item_slot, index_slot)) => {
                        // Inside a ForEach template: capture this row's
                        // item/index (see the Button arm).
                        emit_mov_imm(out, "x5", item_slot as i64);
                        emit_mov_imm(out, "x6", index_slot as i64);
                        out.push_str("    bl _nexa_ui_checkbox_ctx\n");
                    }
                    None => {
                        out.push_str("    bl _nexa_ui_checkbox\n");
                    }
                }
                if label_owns {
                    out.push_str(&format!(
                        "    ldr x0, [x29, #{}]\n    bl ___nexa_release\n",
                        -(self.temp_offset(0) as i64)
                    ));
                }
            }
            UiComponent::Spacer { .. } => {
                self.print_indent(depth, out);
                self.print_static("Spacer", out);
                out.push_str("    bl _nexa_ui_print_nl\n");
                out.push_str("    bl _nexa_ui_spacer\n");
            }
            UiComponent::Divider { .. } => {
                self.print_indent(depth, out);
                self.print_static("Divider", out);
                out.push_str("    bl _nexa_ui_print_nl\n");
                out.push_str("    bl _nexa_ui_divider\n");
            }
            UiComponent::Image { source, .. } => {
                self.print_indent(depth, out);
                self.print_static("Image ", out);
                self.print_expr_value(source, out);
                out.push_str("    bl _nexa_ui_print_nl\n");
                self.gen_expr(source, 0, out);
                out.push_str("    bl _nexa_ui_image\n");
            }
            UiComponent::ForEach { items, span, .. } => {
                let index = foreach_indices
                    .get(span)
                    .copied()
                    .expect("foreach body collected");
                self.print_indent(depth, out);
                self.print_static("ForEach", out);
                out.push_str("    bl _nexa_ui_print_nl\n");
                // Evaluate the array into a temp (no push: the stack
                // must stay 16-byte aligned across the runtime call).
                // x0 is the array data pointer; its length lives in the
                // header at -24. The runtime calls the template function
                // once per element.
                let items_ty = self.expr_type(items);
                let items_owns = self.owned_heap_type(items).is_some();
                self.eval_to_temp(items, 0, out);
                let temp = self.temp_offset(0);
                out.push_str(&format!("    ldr x0, [x29, #{}]\n", -(temp as i64)));
                out.push_str("    ldr x1, [x0, #-24]\n");
                out.push_str(&format!(
                    "    adrp x2, ___nexa_ui_foreach_body_{}@PAGE\n    add x2, x2, ___nexa_ui_foreach_body_{}@PAGEOFF\n",
                    index, index
                ));
                out.push_str("    bl _nexa_ui_foreach\n");
                if items_owns {
                    out.push_str(&format!("    ldr x0, [x29, #{}]\n", -(temp as i64)));
                    self.emit_release_x0(&items_ty, out);
                }
            }
            UiComponent::If {
                cond,
                then_items,
                else_items,
                ..
            } => {
                // Conditional rendering: only the taken branch renders.
                // The branch contents live in a dynamic region (like a
                // ForEach) so the GTK slot sequence stays stable when
                // the branch shape changes between renders.
                self.print_indent(depth, out);
                self.print_static("If", out);
                out.push_str("    bl _nexa_ui_print_nl\n");
                out.push_str("    bl _nexa_ui_begin_dynamic\n");
                self.gen_expr(cond, 0, out);
                let else_label = self.label("ui_if_else");
                let end_label = self.label("ui_if_end");
                out.push_str(&format!("    cbz x0, {}\n", else_label));
                self.gen_ui_items(
                    then_items,
                    depth + 1,
                    handler_indices,
                    foreach_indices,
                    foreach_ctx,
                    out,
                );
                out.push_str(&format!("    b {}\n", end_label));
                out.push_str(&format!("{}:\n", else_label));
                self.gen_ui_items(
                    else_items,
                    depth + 1,
                    handler_indices,
                    foreach_indices,
                    foreach_ctx,
                    out,
                );
                out.push_str(&format!("{}:\n", end_label));
                out.push_str("    bl _nexa_ui_end_dynamic\n");
            }
            UiComponent::Tabs { bound, labels, .. } => {
                self.print_indent(depth, out);
                self.print_static("Tabs selected=", out);
                self.print_expr_value(bound, out);
                out.push_str("    bl _nexa_ui_print_nl\n");
                let slot = match bound {
                    Expr::Variable { name } => self.binding(name.span),
                    _ => 0,
                };
                let labels_ty = self.expr_type(labels);
                let labels_owns = self.owned_heap_type(labels).is_some();
                self.eval_to_temp(labels, 0, out);
                self.eval_to_temp(bound, 1, out);
                out.push_str(&format!(
                    "    ldr x0, [x29, #{}]\n",
                    -(self.temp_offset(0) as i64)
                ));
                out.push_str("    ldr x1, [x0, #-24]\n");
                emit_mov_imm(out, "x2", slot as i64);
                out.push_str(&format!(
                    "    ldr x3, [x29, #{}]\n",
                    -(self.temp_offset(1) as i64)
                ));
                out.push_str("    bl _nexa_ui_tabs\n");
                if labels_owns {
                    out.push_str(&format!(
                        "    ldr x0, [x29, #{}]\n",
                        -(self.temp_offset(0) as i64)
                    ));
                    self.emit_release_x0(&labels_ty, out);
                }
            }
        }
    }

    fn gen_stmt(&mut self, stmt: &Stmt, depth: usize, out: &mut String) {
        match stmt {
            Stmt::Import { .. } => {
                // The module loader removes top-level imports, and the
                // analyzer rejects any that survive; unreachable here.
            }
            Stmt::StructDecl { .. } | Stmt::EnumDecl { .. } => {
                // Struct/enum declarations are resolved by the analyzer;
                // they emit no code (their helpers and, for enums, the
                // variant singletons are emitted once per program).
            }
            Stmt::Match { target, arms, .. } => {
                // Evaluate the target once and keep its pointer in a
                // temp at this depth. The tag branches to the
                // matching arm; the taken arm first binds its
                // payload values into owned slots (retaining heap
                // payloads), then releases an owned target, then
                // runs its body, then releases and zeroes the
                // binding slots. A `return` inside the arm is
                // covered by the function-exit release of the
                // binding slots. The analyzer proved the arms
                // exhaustive, so falling through the chain can only
                // reach the wildcard arm (or nothing).
                let target_ty = self.gen_expr(target, depth, out);
                let temp = self.temp_offset(depth);
                out.push_str(&format!("    str x0, [x29, #{}]\n", -(temp as i64)));
                out.push_str("    ldr x0, [x0]\n");
                let (enum_name, type_args) = match &target_ty {
                    Type::Enum(name, args) => (name.clone(), args.clone()),
                    _ => unreachable!("match target is an enum (semantics)"),
                };
                let def = self.analyzed.enums[&enum_name].instantiated(&type_args);
                let owned_ty = self.owned_heap_type(target);
                let end = self.label("match_end");
                let mut arm_labels: Vec<Option<String>> = Vec::new();
                for arm in arms {
                    match &arm.pattern {
                        Pattern::Variant { name: variant, .. } => {
                            let tag = def
                                .variants
                                .iter()
                                .position(|v| v.name == variant.name)
                                .expect("the analyzer checked the variant exists");
                            let lbl = self.label("match_arm");
                            out.push_str(&format!(
                                "    cmp x0, #{}\n    b.eq {}\n",
                                tag, lbl
                            ));
                            arm_labels.push(Some(lbl));
                        }
                        Pattern::Wildcard { .. } => {
                            arm_labels.push(Some(self.label("match_arm")));
                        }
                    }
                }
                let fallthrough = arms
                    .iter()
                    .zip(arm_labels.iter())
                    .find(|(arm, _)| matches!(arm.pattern, Pattern::Wildcard { .. }))
                    .and_then(|(_, lbl)| lbl.clone())
                    .unwrap_or_else(|| end.clone());
                out.push_str(&format!("    b {}\n", fallthrough));
                for (arm, lbl) in arms.iter().zip(arm_labels.iter()) {
                    if let Some(lbl) = lbl {
                        out.push_str(&format!("{}:\n", lbl));
                    }
                    let mut binding_slots: Vec<(usize, Type)> = Vec::new();
                    if let Pattern::Variant {
                        name: variant,
                        bindings,
                        ..
                    } = &arm.pattern
                    {
                        let payload = def
                            .payload_of(&variant.name)
                            .expect("the analyzer checked the variant exists")
                            .to_vec();
                        for (i, binding) in bindings.iter().enumerate() {
                            if binding.name != "_" {
                                let slot = self.binding(binding.span);
                                let payload_ty = payload[i].clone();
                                let off = 8 + 8 * i;
                                if payload_ty == Type::Float {
                                    out.push_str(&format!(
                                        "    ldr x9, [x29, #{}]\n    ldr d0, [x9, #{}]\n",
                                        -(temp as i64), off
                                    ));
                                } else {
                                    out.push_str(&format!(
                                        "    ldr x9, [x29, #{}]\n    ldr x0, [x9, #{}]\n",
                                        -(temp as i64), off
                                    ));
                                }
                                self.store_replacing_raw(&payload_ty, slot, out);
                                binding_slots.push((slot, payload_ty));
                            }
                        }
                    }
                    if let Some(owned_ty) = &owned_ty {
                        out.push_str(&format!("    ldr x0, [x29, #{}]\n", -(temp as i64)));
                        self.emit_release_x0(owned_ty, out);
                    }
                    for stmt in &arm.body.statements {
                        self.gen_stmt(stmt, depth, out);
                    }
                    for (slot, payload_ty) in &binding_slots {
                        if payload_ty.is_heap() {
                            self.load_ptr_slot(*slot, out);
                            self.emit_release_x0(payload_ty, out);
                            if let Some(reg) = self.slot_reg(*slot) {
                                out.push_str(&format!("    mov {}, #0\n", reg));
                            } else if self.is_state_slot(*slot) {
                                out.push_str("    adrp x9, ____nexa_ui_state@PAGE\n    add x9, x9, ____nexa_ui_state@PAGEOFF\n");
                                out.push_str(&format!("    str xzr, [x9, #{}]\n", slot * 8));
                            } else {
                                out.push_str(&format!(
                                    "    str xzr, [x29, #{}]\n",
                                    -(self.offset(*slot) as i64)
                                ));
                            }
                        }
                    }
                    out.push_str(&format!("    b {}\n", end));
                }
                out.push_str(&format!("{}:\n", end));
            }
            Stmt::Let { name, value, .. }
            | Stmt::Var { name, value, .. }
            | Stmt::Const { name, value, .. } => {
                let ty = self.gen_expr(value, depth, out);
                let slot = self.binding(name.span);
                self.store_replacing(value, &ty, slot, out);
            }
            Stmt::Assign { target, value, .. } => {
                match target {
                    Expr::Variable { name } => {
                        let slot = self.binding(name.span);
                        if !self.try_gen_self_assign(slot, value, out) {
                            let ty = self.gen_expr(value, depth, out);
                            self.store_replacing(value, &ty, slot, out);
                        }
                    }
                    Expr::Field { .. } => {
                        self.gen_field_assign(target, value, depth, out);
                    }
                    Expr::Index { base, index, .. } => {
                        self.gen_index_assign(base, index, value, target.span(), depth, out);
                    }
                    _ => unreachable!("the parser only builds Variable, Field or Index targets"),
                }
            }
            Stmt::UiApp { .. } => {
                // A UI application is compiled by generate_ui_analyzed, not
                // as a statement inside a function body.
            }
            Stmt::If {
                condition,
                then_branch,
                else_branch,
                ..
            } => {
                // A constant condition keeps only the taken branch.
                if let Some(ConstVal::Bool(b)) = const_eval(condition) {
                    let branch = if b {
                        Some(then_branch)
                    } else {
                        else_branch.as_ref()
                    };
                    if let Some(block) = branch {
                        for s in &block.statements {
                            self.gen_stmt(s, depth, out);
                        }
                    }
                    return;
                }
                let else_lbl = self.label("else");
                let end_lbl = self.label("endif");
                self.gen_branch(
                    condition,
                    if else_branch.is_some() {
                        &else_lbl
                    } else {
                        &end_lbl
                    },
                    false,
                    depth,
                    out,
                );
                for s in &then_branch.statements {
                    self.gen_stmt(s, depth, out);
                }
                if let Some(eb) = else_branch {
                    out.push_str(&format!("    b {}\n{}:\n", end_lbl, else_lbl));
                    for s in &eb.statements {
                        self.gen_stmt(s, depth, out);
                    }
                }
                out.push_str(&format!("{}:\n", end_lbl));
            }
            Stmt::While {
                condition, body, ..
            } => {
                // `while false` never runs; anything else keeps looping.
                if const_eval(condition) == Some(ConstVal::Bool(false)) {
                    return;
                }
                let start = self.label("while_start");
                let end = self.label("while_end");
                out.push_str(&format!("{}:\n", start));
                self.gen_branch(condition, &end, false, depth, out);
                self.loop_stack.push((start.clone(), end.clone()));
                for s in &body.statements {
                    self.gen_stmt(s, depth, out);
                }
                self.loop_stack.pop();
                out.push_str(&format!("    b {}\n{}:\n", start, end));
            }
            Stmt::Repeat { count, body, span } => {
                let start = self.label("repeat_start");
                let next = self.label("repeat_next");
                let end = self.label("repeat_end");
                let slot = self.analyzed.repeat_counters[span];
                let off = self.offset(slot);
                self.gen_expr(count, depth, out);
                out.push_str(&format!("    str x0, [x29, #{}]\n", -(off as i64)));
                out.push_str(&format!("{}:\n", start));
                out.push_str(&format!("    ldr x0, [x29, #{}]\n", -(off as i64)));
                out.push_str("    cmp x0, #0\n");
                out.push_str(&format!("    b.le {}\n", end));
                // `continue` still counts the iteration down.
                self.loop_stack.push((next.clone(), end.clone()));
                for s in &body.statements {
                    self.gen_stmt(s, depth, out);
                }
                self.loop_stack.pop();
                out.push_str(&format!("{}:\n", next));
                out.push_str(&format!("    ldr x9, [x29, #{}]\n", -(off as i64)));
                out.push_str("    sub x9, x9, #1\n");
                out.push_str(&format!("    str x9, [x29, #{}]\n", -(off as i64)));
                out.push_str(&format!("    b {}\n{}:\n", start, end));
            }
            Stmt::For {
                item,
                index,
                iterable,
                body,
                span,
            } => {
                // Evaluate the iterable once and retain it in the
                // loop's array slot, so append/rebinding inside the
                // body cannot change what is iterated (append is
                // copy-on-write on a shared array). The length is
                // re-read every iteration, so remove_at shrinking
                // the shared array ends the loop instead of reading
                // past the new end.
                let loop_slots = self.analyzed.for_loops[span];
                let item_slot = self.binding(item.span);
                let elem_ty = self.analyzed.slot_types[item_slot].clone();
                let array_ty = self.gen_expr(iterable, depth, out);
                self.store_replacing(iterable, &array_ty, loop_slots.array, out);
                out.push_str("    mov x0, #0\n");
                self.store_slot(out, &Type::Int, loop_slots.counter);
                let start = self.label("for_start");
                let next = self.label("for_next");
                let end = self.label("for_end");
                out.push_str(&format!("{}:\n", start));
                self.load_ptr_slot(loop_slots.array, out);
                out.push_str("    mov x10, x0\n");
                self.load_ptr_slot(loop_slots.counter, out);
                out.push_str("    mov x9, x0\n");
                out.push_str("    ldr x11, [x10, #-24]\n");
                out.push_str("    cmp x9, x11\n");
                out.push_str(&format!("    b.hs {}\n", end));
                if elem_ty == Type::Float {
                    out.push_str("    ldr d0, [x10, x9, lsl #3]\n");
                } else {
                    out.push_str("    ldr x0, [x10, x9, lsl #3]\n");
                }
                // The element is borrowed from the array: retain it
                // into the item slot, releasing the previous
                // iteration's element.
                self.store_replacing_raw(&elem_ty, item_slot, out);
                if let Some(index) = index {
                    self.load_ptr_slot(loop_slots.counter, out);
                    self.store_slot(out, &Type::Int, self.binding(index.span));
                }
                self.loop_stack.push((next.clone(), end.clone()));
                for s in &body.statements {
                    self.gen_stmt(s, depth, out);
                }
                self.loop_stack.pop();
                out.push_str(&format!("{}:\n", next));
                self.load_ptr_slot(loop_slots.counter, out);
                out.push_str("    add x0, x0, #1\n");
                self.store_slot(out, &Type::Int, loop_slots.counter);
                out.push_str(&format!("    b {}\n{}:\n", start, end));
            }
            Stmt::Break { .. } => {
                let (_, end) = self
                    .loop_stack
                    .last()
                    .expect("break inside a loop (semantics)");
                out.push_str(&format!("    b {}\n", end));
            }
            Stmt::Continue { .. } => {
                let (next, _) = self
                    .loop_stack
                    .last()
                    .expect("continue inside a loop (semantics)");
                out.push_str(&format!("    b {}\n", next));
            }
            Stmt::Expr(expr) => {
                let ty = self.gen_expr(expr, depth, out);
                if let Some(owned_ty) = self.owned_heap_type(expr) {
                    debug_assert_eq!(ty, owned_ty);
                    self.emit_release_x0(&owned_ty, out);
                }
            }
            Stmt::Return { value, .. } => {
                // The value is already in x0 (or d0 for Float); jump to
                // the enclosing function epilogue, which leaves it there.
                if let Some(expr) = value {
                    self.gen_expr(expr, depth, out);
                    // A heap value borrowed from a slot (a variable or a
                    // field) is released by the function's exit code, so
                    // retain it here: the caller owns the returned
                    // reference. A fresh heap value is transferred as-is.
                    let ty = self.expr_type(expr);
                    if ty.is_heap()
                        && self.owned_heap_type(expr).is_none()
                    {
                        out.push_str("    bl ___nexa_retain\n");
                    }
                }
                if let Some(label) = &self.return_label {
                    out.push_str(&format!("    b {}\n", label));
                }
            }
            Stmt::Action { .. } => {}
        }
    }

    fn gen_expr(&mut self, expr: &Expr, depth: usize, out: &mut String) -> Type {
        let result_ty = self.expr_type(expr);
        // Constant folding: a wholly constant expression is evaluated at
        // compile time, so no code is emitted for it at all.
        if let Some(folded) = const_eval(expr) {
            self.emit_const(&folded, out);
            return result_ty;
        }
        match expr {
            Expr::Literal { lit, .. } => match lit {
                Literal::Int(v) => emit_mov_imm(out, "x0", *v),
                Literal::Bool(v) => {
                    out.push_str(&format!("    mov x0, #{}\n", if *v { 1 } else { 0 }))
                }
                Literal::Str(s) => {
                    let label = self.label("str");
                    self.strings.push((label.clone(), s.clone()));
                    out.push_str(&format!(
                        "    adrp x0, {}@PAGE\n    add x0, x0, {}@PAGEOFF\n",
                        label, label
                    ));
                }
                Literal::Float(v) => {
                    let label = self.label("float");
                    self.floats.push((label.clone(), v.to_bits()));
                    out.push_str(&format!(
                        "    adrp x9, {}@PAGE\n    ldr d0, [x9, {}@PAGEOFF]\n",
                        label, label
                    ));
                }
            },
            Expr::Variable { name } => {
                let slot = self.binding(name.span);
                if self.is_state_slot(slot) {
                    out.push_str("    adrp x9, ___nexa_ui_state@PAGE\n    add x9, x9, ___nexa_ui_state@PAGEOFF\n");
                    if result_ty == Type::Float {
                        out.push_str(&format!("    ldr d0, [x9, #{}]\n", slot * 8));
                    } else {
                        out.push_str(&format!("    ldr x0, [x9, #{}]\n", slot * 8));
                    }
                } else if let Some(reg) = self.slot_reg(slot) {
                    if result_ty == Type::Float {
                        out.push_str(&format!("    fmov d0, {}\n", reg));
                    } else {
                        out.push_str(&format!("    mov x0, {}\n", reg));
                    }
                } else {
                    let off = self.offset(slot);
                    if result_ty == Type::Float {
                        out.push_str(&format!("    ldr d0, [x29, #{}]\n", -(off as i64)));
                    } else {
                        out.push_str(&format!("    ldr x0, [x29, #{}]\n", -(off as i64)));
                    }
                }
            }
            Expr::Unary { op, expr, .. } => {
                let ty = self.gen_expr(expr, depth, out);
                match op {
                    UnaryOp::Negate if ty == Type::Float => {
                        out.push_str("    fneg d0, d0\n");
                    }
                    UnaryOp::Negate => {
                        out.push_str("    negs x0, x0\n");
                        self.emit_overflow_trap(out, expr.span());
                    }
                    UnaryOp::Not => {
                        out.push_str("    cmp x0, #0\n    cset x0, eq\n")
                    }
                }
            }
            Expr::Binary {
                left, op, right, ..
            } => {
                if matches!(op, BinaryOp::And | BinaryOp::Or) {
                    let short = self.label("logic_short");
                    let end = self.label("logic_end");
                    self.gen_expr(left, depth, out);
                    out.push_str("    cmp x0, #0\n");
                    out.push_str(&format!(
                        "    {} {}\n",
                        if *op == BinaryOp::And { "b.eq" } else { "b.ne" },
                        short
                    ));
                    self.gen_expr(right, depth, out);
                    out.push_str(&format!(
                        "    b {}\n{}:\n    mov x0, #{}\n{}:\n",
                        end,
                        short,
                        if *op == BinaryOp::And { 0 } else { 1 },
                        end
                    ));
                    return Type::Bool;
                }

                // Integer/boolean comparisons use the peephole path.
                let left_ty_static = self.expr_type(left);
                if (left_ty_static == Type::Int || left_ty_static == Type::Bool)
                    && matches!(
                        op,
                        BinaryOp::Equal
                            | BinaryOp::NotEqual
                            | BinaryOp::Less
                            | BinaryOp::LessEq
                            | BinaryOp::Greater
                            | BinaryOp::GreaterEq
                    )
                {
                    let eff = self.gen_int_cmp(left, *op, right, depth, out);
                    let set = match eff {
                        BinaryOp::Equal => "eq",
                        BinaryOp::NotEqual => "ne",
                        BinaryOp::Less => "lt",
                        BinaryOp::LessEq => "le",
                        BinaryOp::Greater => "gt",
                        BinaryOp::GreaterEq => "ge",
                        _ => unreachable!(),
                    };
                    out.push_str(&format!("    cset x0, {}\n", set));
                    return result_ty;
                }

                let left_ty = self.gen_expr(left, depth, out);
                let temp = self.temp_offset(depth);
                store_temp(out, &left_ty, temp);
                let right_ty = self.gen_expr(right, depth + 1, out);
                let right_temp = self.temp_offset(depth + 1);
                store_temp(out, &right_ty, right_temp);
                if left_ty == Type::Float {
                    out.push_str(&format!("    ldr d0, [x29, #{}]\n", -(temp as i64)));
                    out.push_str(&format!("    ldr d1, [x29, #{}]\n", -(right_temp as i64)));
                } else {
                    out.push_str(&format!("    ldr x0, [x29, #{}]\n", -(temp as i64)));
                    out.push_str(&format!("    ldr x1, [x29, #{}]\n", -(right_temp as i64)));
                }

                if left_ty == Type::String {
                    // Operands that are themselves concatenations (or
                    // values loaded out of a fresh container) are owned
                    // temporaries: the comparison/concatenation has read
                    // them, so they are released now. The result in x0 is
                    // saved across the releases.
                    let left_owns = self.owned_heap_type(left).is_some();
                    let right_owns = self.owned_heap_type(right).is_some();
                    match op {
                        BinaryOp::Add => {
                            self.load_err_loc(out, expr.span());
                            out.push_str("    bl ___nexa_concat\n");
                        }
                        BinaryOp::Equal | BinaryOp::NotEqual => {
                            out.push_str("    bl ___nexa_str_eq\n");
                        }
                        _ => unreachable!("string ordering rejected by semantics"),
                    }
                    if left_owns || right_owns {
                        out.push_str("    str x0, [sp, #-16]!\n");
                        if left_owns {
                            out.push_str(&format!(
                                "    ldr x0, [x29, #{}]\n    bl ___nexa_release\n",
                                -(temp as i64)
                            ));
                        }
                        if right_owns {
                            out.push_str(&format!(
                                "    ldr x0, [x29, #{}]\n    bl ___nexa_release\n",
                                -(right_temp as i64)
                            ));
                        }
                        out.push_str("    ldr x0, [sp], #16\n");
                    }
                    if *op == BinaryOp::NotEqual {
                        out.push_str("    eor x0, x0, #1\n");
                    }
                    return result_ty;
                }

                if matches!(left_ty, Type::Struct(_)) {
                    // Struct equality is field-wise (see
                    // ___nexa_struct_eq_<Name>). The left operand is in
                    // x0 (its temp slot) and the right one in x1;
                    // owned struct literals are released after the call.
                    let name = match &left_ty {
                        Type::Struct(n) => n.clone(),
                        _ => unreachable!(),
                    };
                    let left_owns = self.owned_heap_type(left).is_some();
                    let right_owns = self.owned_heap_type(right).is_some();
                    out.push_str(&format!("    bl ___nexa_struct_eq_{}\n", name));
                    if left_owns || right_owns {
                        // Stash the result in 16 bytes of stack (not
                        // push/pop) so the stack stays aligned for the
                        // release calls.
                        out.push_str("    str x0, [sp, #-16]!\n");
                        if left_owns {
                            out.push_str(&format!(
                                "    ldr x0, [x29, #{}]\n    bl ___nexa_release_{}\n",
                                -(temp as i64), name
                            ));
                        }
                        if right_owns {
                            out.push_str(&format!(
                                "    ldr x0, [x29, #{}]\n    bl ___nexa_release_{}\n",
                                -(right_temp as i64), name
                            ));
                        }
                        out.push_str("    ldr x0, [sp], #16\n");
                    }
                    if *op == BinaryOp::NotEqual {
                        out.push_str("    eor x0, x0, #1\n");
                    }
                    return result_ty;
                }

                if matches!(left_ty, Type::Enum(_, _)) {
                    // Enum equality is tag + payload, never by
                    // pointer: two values of the same variant with
                    // equal payloads compare equal however they were
                    // produced. Left is in x0 (its temp slot), right
                    // in x1; owned operands are released after.
                    let left_owns = self.owned_heap_type(left).is_some();
                    let right_owns = self.owned_heap_type(right).is_some();
                    out.push_str(&format!("    bl {}\n", Self::enum_eq_label(&left_ty)));
                    if left_owns || right_owns {
                        out.push_str("    str x0, [sp, #-16]!\n");
                        if left_owns {
                            out.push_str(&format!(
                                "    ldr x0, [x29, #{}]\n",
                                -(temp as i64)
                            ));
                            self.emit_release_x0(&left_ty, out);
                        }
                        if right_owns {
                            out.push_str(&format!(
                                "    ldr x0, [x29, #{}]\n",
                                -(right_temp as i64)
                            ));
                            self.emit_release_x0(&left_ty, out);
                        }
                        out.push_str("    ldr x0, [sp], #16\n");
                    }
                    if *op == BinaryOp::NotEqual {
                        out.push_str("    eor x0, x0, #1\n");
                    }
                    return result_ty;
                }

                if left_ty == Type::Float {
                    match op {
                        BinaryOp::Add => out.push_str("    fadd d0, d0, d1\n"),
                        BinaryOp::Sub => out.push_str("    fsub d0, d0, d1\n"),
                        BinaryOp::Mul => out.push_str("    fmul d0, d0, d1\n"),
                        BinaryOp::Div => out.push_str("    fdiv d0, d0, d1\n"),
                        BinaryOp::Mod => {
                            // fmod is provided by libm.
                            out.push_str("    bl _fmod\n");
                        }
                        _ => {
                            let false_lbl = self.label("cmp_false");
                            let end = self.label("cmp_end");
                            out.push_str("    fcmp d0, d1\n");
                            // NaN makes every comparison false (matching
                            // the x86 backend, which jumps on parity).
                            out.push_str(&format!("    b.vs {}\n", false_lbl));
                            let set = match op {
                                BinaryOp::Equal => "eq",
                                BinaryOp::NotEqual => "ne",
                                BinaryOp::Less => "lt",
                                BinaryOp::LessEq => "le",
                                BinaryOp::Greater => "gt",
                                BinaryOp::GreaterEq => "ge",
                                _ => unreachable!(),
                            };
                            out.push_str(&format!("    cset x0, {}\n    b {}\n{}:\n    mov x0, #0\n{}:\n", set, end, false_lbl, end));
                        }
                    }
                    return result_ty;
                }

                match op {
                    BinaryOp::Add => {
                        out.push_str("    adds x0, x0, x1\n");
                        self.emit_overflow_trap(out, expr.span());
                    }
                    BinaryOp::Sub => {
                        out.push_str("    subs x0, x0, x1\n");
                        self.emit_overflow_trap(out, expr.span());
                    }
                    BinaryOp::Mul => {
                        // 64-bit signed multiply with overflow detection:
                        // the high 64 bits (smulh) must be the sign
                        // extension of the low 64 bits (mul). smulh runs
                        // first, while x0 still holds the left operand.
                        out.push_str(
                            "    smulh x9, x0, x1\n    mul x0, x0, x1\n    cmp x9, x0, asr #63\n",
                        );
                        let ok = self.label("ovf_ok");
                        out.push_str(&format!("    b.eq {ok}\n"));
                        self.emit_runtime_error(out, ".Lerr_int_overflow", expr.span());
                        out.push_str(&format!("{ok}:\n"));
                    }
                    BinaryOp::Div => {
                        self.load_err_loc(out, expr.span());
                        out.push_str("    bl ___nexa_div\n");
                    }
                    BinaryOp::Mod => {
                        self.load_err_loc(out, expr.span());
                        out.push_str("    bl ___nexa_mod\n");
                    }
                    _ => unreachable!("integer comparisons use the peephole path"),
                }
            }
            Expr::Call {
                callee, args, span, ..
            } => {
                if callee.name == "assert" {
                    let ok = self.label("assert_ok");
                    self.gen_expr(&args[0], depth, out);
                    out.push_str("    cmp x0, #0\n");
                    out.push_str(&format!("    b.ne {}\n", ok));
                    self.emit_runtime_error(out, ".Lerr_assert", *span);
                    out.push_str(&format!("{}:\n", ok));
                    out.push_str("    mov x0, #0\n");
                    return Type::Void;
                }

                if callee.name == "print" {
                    let ty = self.gen_expr(&args[0], depth, out);
                    match ty {
                        Type::Float => out.push_str("    bl ___nexa_print_float\n"),
                        Type::String => {
                            if self.owned_heap_type(&args[0]).is_some() {
                                // A concatenation (or a value loaded out
                                // of a fresh container) printed directly
                                // is a temporary: print borrows it, then
                                // it is released.
                                out.push_str(
                                    "    str x0, [sp, #-16]!\n    bl ___nexa_print_string\n    ldr x0, [sp], #16\n    bl ___nexa_release\n",
                                );
                            } else {
                                out.push_str("    bl ___nexa_print_string\n")
                            }
                        }
                        Type::Bool => {
                            out.push_str("    bl ___nexa_print_bool\n")
                        }
                        Type::Struct(name) => {
                            // The helper prints with no trailing newline;
                            // the call site adds it. A struct literal
                            // printed directly is a temporary: print
                            // borrows it, then it is released. The
                            // pointer is stashed in 16 bytes of stack
                            // (not push/pop) so the stack stays aligned
                            // for the printf calls inside the helper.
                            if self.owned_heap_type(&args[0]).is_some() {
                                out.push_str(&format!(
                                    "    sub sp, sp, #16\n    str x0, [sp]\n    bl ___nexa_print_{}\n    mov w0, #10\n    bl _putchar\n    ldr x0, [sp]\n    add sp, sp, #16\n    bl ___nexa_release_{}\n",
                                    name, name
                                ));
                            } else {
                                out.push_str(&format!(
                                    "    bl ___nexa_print_{}\n    mov w0, #10\n    bl _putchar\n",
                                    name
                                ));
                            }
                        }
                        Type::Enum(_, _) => {
                            // Like a struct: the helper prints with no
                            // trailing newline and the call site adds
                            // it; an owned temporary is released after.
                            if self.owned_heap_type(&args[0]).is_some() {
                                out.push_str(&format!(
                                    "    sub sp, sp, #16\n    str x0, [sp]\n    bl {}\n    mov w0, #10\n    bl _putchar\n    ldr x0, [sp]\n    add sp, sp, #16\n    bl {}\n",
                                    Self::enum_print_label(&ty),
                                    Self::release_label(&ty).unwrap()
                                ));
                            } else {
                                out.push_str(&format!(
                                    "    bl {}\n    mov w0, #10\n    bl _putchar\n",
                                    Self::enum_print_label(&ty)
                                ));
                            }
                        }
                        _ => out.push_str("    bl ___nexa_print_int\n"),
                    }
                    out.push_str("    mov x0, #0\n");
                    return Type::Void;
                }

                if callee.name == "len" {
                    // Arrays keep their length in the header at -24; strings
                    // are NUL-terminated, so their length comes from strlen.
                    let arg_ty = self.gen_expr(&args[0], depth, out);
                    match arg_ty {
                        Type::String => {
                            if self.owned_heap_type(&args[0]).is_some() {
                                // A fresh string temporary: measure it,
                                // then release it (pointer and length are
                                // stashed in 16 bytes of stack so the
                                // stack stays aligned for the calls).
                                out.push_str("    sub sp, sp, #16\n    str x0, [sp]\n");
                                out.push_str("    bl _strlen\n");
                                out.push_str("    str x0, [sp, #8]\n");
                                out.push_str("    ldr x0, [sp]\n");
                                self.emit_release_x0(&arg_ty, out);
                                out.push_str("    ldr x0, [sp, #8]\n    add sp, sp, #16\n");
                            } else {
                                out.push_str("    bl _strlen\n");
                            }
                        }
                        _ => {
                            if self.owned_heap_type(&args[0]).is_some() {
                                // A fresh array literal: read its length,
                                // then release it (it is a temporary). The
                                // length is stashed above the pointer in 16
                                // bytes of stack so the stack stays aligned
                                // for the release call.
                                out.push_str("    sub sp, sp, #16\n    str x0, [sp]\n");
                                out.push_str("    ldr x0, [x0, #-24]\n");
                                out.push_str("    str x0, [sp, #8]\n");
                                out.push_str("    ldr x0, [sp]\n");
                                self.emit_release_x0(&arg_ty, out);
                                out.push_str("    ldr x0, [sp, #8]\n    add sp, sp, #16\n");
                            } else {
                                out.push_str("    ldr x0, [x0, #-24]\n");
                            }
                        }
                    }
                    return Type::Int;
                }

                if callee.name == "append" {
                    // append(arr, value): grow the array in place
                    // (copy-on-write when shared). The helper returns the
                    // possibly-new array pointer, which is stored back
                    // into the variable's slot; the old pointer was
                    // already handled by the helper, so this is a plain
                    // store, not store_replacing. A borrowed heap value
                    // is retained exactly once before the call (the
                    // array now owns a reference to it).
                    // ___nexa_retain preserves x0, so the value is still
                    // there afterwards. A non-Float value moves to x1
                    // before the array is loaded into x0 (the load
                    // would clobber it); a Float value lives in d0, so
                    // the array loads first and fmov moves it after.
                    let Expr::Variable { name } = &args[0] else {
                        unreachable!("append's first argument is a variable (semantics)")
                    };
                    let slot = self.binding(name.span);
                    let arr_ty = self.gen_expr(&args[0], depth, out);
                    let elem_ty = match &arr_ty {
                        Type::Array(elem) => (**elem).clone(),
                        _ => unreachable!("append's first argument is an array (semantics)"),
                    };
                    let arr_temp = self.temp_offset(depth);
                    store_temp(out, &arr_ty, arr_temp);
                    let value_ty = self.gen_expr(&args[1], depth + 1, out);
                    if value_ty.is_heap()
                        && self.owned_heap_type(&args[1]).is_none()
                    {
                        out.push_str("    bl ___nexa_retain\n");
                    }
                    self.load_err_loc(out, *span);
                    if value_ty == Type::Float {
                        out.push_str(&format!(
                            "    ldr x0, [x29, #{}]\n    fmov x1, d0\n",
                            -(arr_temp as i64)
                        ));
                    } else {
                        out.push_str(&format!(
                            "    mov x1, x0\n    ldr x0, [x29, #{}]\n",
                            -(arr_temp as i64)
                        ));
                    }
                    out.push_str(&format!(
                        "    bl ___nexa_append_array_{}\n",
                        Self::type_mangle(&elem_ty)
                    ));
                    self.store_slot(out, &arr_ty, slot);
                    out.push_str("    mov x0, #0\n");
                    return Type::Void;
                }

                if callee.name == "remove_at" {
                    // remove_at(arr, index): delete one element in place,
                    // shifting the tail down with memmove. The removed
                    // element is released when it owns heap data; the
                    // array pointer never changes, so nothing is stored
                    // back. An out-of-range index traps like an index load.
                    let Expr::Variable { name } = &args[0] else {
                        unreachable!("remove_at's first argument is a variable (semantics)")
                    };
                    let _ = self.binding(name.span);
                    let arr_ty = self.gen_expr(&args[0], depth, out);
                    let elem_ty = match &arr_ty {
                        Type::Array(elem) => (**elem).clone(),
                        _ => unreachable!("remove_at's first argument is an array (semantics)"),
                    };
                    let arr_temp = self.temp_offset(depth);
                    store_temp(out, &arr_ty, arr_temp);
                    let _index_ty = self.gen_expr(&args[1], depth + 1, out);
                    let index_temp = self.temp_offset(depth + 1);
                    store_temp(out, &Type::Int, index_temp);
                    let bounds = self.label("bounds");
                    let done = self.label("remove_at_done");
                    out.push_str(&format!("    ldr x0, [x29, #{}]\n", -(index_temp as i64)));
                    out.push_str("    cmp x0, #0\n");
                    out.push_str(&format!("    b.lt {}\n", bounds));
                    out.push_str(&format!("    ldr x9, [x29, #{}]\n", -(arr_temp as i64)));
                    out.push_str("    ldr x10, [x9, #-24]\n");
                    out.push_str("    cmp x0, x10\n");
                    out.push_str(&format!("    b.hs {}\n", bounds));
                    if Self::release_label(&elem_ty).is_some() {
                        out.push_str("    ldr x0, [x9, x0, lsl #3]\n");
                        self.emit_release_x0(&elem_ty, out);
                        // The release call may clobber x0; reload the
                        // index and the array pointer from their temps.
                        out.push_str(&format!("    ldr x0, [x29, #{}]\n", -(index_temp as i64)));
                        out.push_str(&format!("    ldr x9, [x29, #{}]\n", -(arr_temp as i64)));
                    }
                    self.spill_float_regs(out);
                    out.push_str(&format!("    ldr x11, [x29, #{}]\n", -(index_temp as i64)));
                    out.push_str("    add x0, x9, x11, lsl #3\n");
                    out.push_str("    add x1, x0, #8\n");
                    out.push_str("    ldr x2, [x9, #-24]\n");
                    out.push_str("    sub x2, x2, x11\n");
                    out.push_str("    sub x2, x2, #1\n");
                    out.push_str("    lsl x2, x2, #3\n");
                    out.push_str("    bl _memmove\n");
                    self.reload_float_regs(out);
                    out.push_str(&format!("    ldr x9, [x29, #{}]\n", -(arr_temp as i64)));
                    out.push_str("    ldr x10, [x9, #-24]\n");
                    out.push_str("    sub x10, x10, #1\n");
                    out.push_str("    str x10, [x9, #-24]\n");
                    out.push_str("    mov x0, #0\n");
                    out.push_str(&format!("    b {}\n", done));
                    out.push_str(&format!("{}:\n", bounds));
                    self.emit_runtime_error(out, ".Lerr_index", *span);
                    out.push_str(&format!("{}:\n", done));
                    return Type::Void;
                }

                if callee.name == "save_text" || callee.name == "load_text" || callee.name == "split" || callee.name == "now" || callee.name == "today" || callee.name == "format_datetime" || callee.name == "json_escape" || callee.name == "json_has" || callee.name == "json_get_string" || callee.name == "json_get_int" || callee.name == "json_get_float" || callee.name == "json_get_bool" || callee.name == "http_get" || callee.name == "http_post" || callee.name == "http_get_headers" || callee.name == "http_post_headers" || callee.name == "http_status" || callee.name == "substring" || callee.name == "char_at" || callee.name == "to_string" || callee.name == "parse_int" || callee.name == "parse_float" || callee.name == "args" || callee.name == "exit" || callee.name == "eprint" {
                    // File builtins (src/file_runtime.c, linked into
                    // every program; Mach-O adds the leading underscore,
                    // so __nexa_save_text is ___nexa_save_text here).
                    // Arguments are borrowed; owned temporaries are
                    // released after the call. load_text/split return a
                    // fresh owned heap value.
                    let mut temps = Vec::new();
                    let mut arg_tys = Vec::new();
                    for (i, arg) in args.iter().enumerate() {
                        let ty = self.gen_expr(arg, depth + i, out);
                        let temp = self.temp_offset(depth + i);
                        store_temp(out, &ty, temp);
                        temps.push(temp);
                        arg_tys.push(ty);
                    }
                    self.spill_float_regs(out);
                    if !temps.is_empty() {
                        out.push_str(&format!("    ldr x0, [x29, #{}]\n", -(temps[0] as i64)));
                    }
                    if temps.len() > 1 {
                        out.push_str(&format!("    ldr x1, [x29, #{}]\n", -(temps[1] as i64)));
                    }
                    if temps.len() > 2 {
                        out.push_str(&format!("    ldr x2, [x29, #{}]\n", -(temps[2] as i64)));
                    }
                    if callee.name == "save_text" {
                        // save_text's C runtime takes the call site's
                        // error location as a third argument.
                        self.load_err_loc(out, *span);
                    }
                    // to_string dispatches on its argument type to a
                    // per-type runtime helper; a Float argument's bits
                    // ride in the integer register like every builtin
                    // argument (see __nexa_to_string_float).
                    let symbol = if callee.name == "to_string" || callee.name == "eprint" {
                        match arg_tys[0] {
                            Type::Float => format!("__nexa_{}_float", callee.name),
                            Type::Bool => format!("__nexa_{}_bool", callee.name),
                            Type::String => format!("__nexa_{}_string", callee.name),
                            _ => format!("__nexa_{}_int", callee.name),
                        }
                    } else {
                        format!("__nexa_{}", callee.name)
                    };
                    out.push_str(&format!("    bl _{}\n", symbol));
                    self.reload_float_regs(out);
                    let owned: Vec<(usize, Type)> = args
                        .iter()
                        .enumerate()
                        .filter_map(|(i, a)| {
                            self.owned_heap_type(a).map(|ty| (temps[i], ty))
                        })
                        .collect();
                    if !owned.is_empty() {
                        // Preserve the result in x0 across the releases;
                        // 16 bytes of stack keeps SP 16-byte aligned.
                        out.push_str("    sub sp, sp, #16\n    str x0, [sp]\n");
                        for (temp, ty) in owned {
                            out.push_str(&format!("    ldr x0, [x29, #{}]\n", -(temp as i64)));
                            self.emit_release_x0(&ty, out);
                        }
                        out.push_str("    ldr x0, [sp]\n    add sp, sp, #16\n");
                    }
                    return match callee.name.as_str() {
                        "save_text" | "exit" | "eprint" => {
                            out.push_str("    mov x0, #0\n");
                            Type::Void
                        }
                        "load_text" | "today" | "format_datetime" | "json_escape" | "json_get_string" | "http_get" | "http_post" | "http_get_headers" | "http_post_headers" | "substring" | "char_at" | "to_string" => Type::String,
                        "now" | "json_get_int" | "http_status" | "parse_int" => Type::Int,
                        "json_has" | "json_get_bool" => Type::Bool,
                        "json_get_float" | "parse_float" => {
                            // The runtime returns the double's bits in
                            // x0; move them to the float register.
                            out.push_str("    fmov d0, x0\n");
                            Type::Float
                        }
                        _ => Type::Array(Box::new(Type::String)), // split / args
                    };
                }

                let overloads = &self.analyzed.actions[&callee.name];
                let target = self
                    .analyzed
                    .call_targets
                    .get(span)
                    .copied()
                    .unwrap_or(0);
                let sig = &overloads[target];
                for (i, arg) in args.iter().enumerate() {
                    let ty = self.gen_expr(arg, depth + i, out);
                    let temp = self.temp_offset(depth + i);
                    store_temp(out, &ty, temp);
                }
                // A heap argument copied from a variable or a field aliases
                // the caller's buffer: retain it, so the callee's exit
                // release does not free the caller's value. A fresh heap
                // value (a concatenation, a struct literal, an array
                // literal) is transferred to the callee, which releases
                // it at exit.
                for (i, (arg, ty)) in args.iter().zip(sig.params.iter()).enumerate() {
                    if ty.is_heap()
                        && self.owned_heap_type(arg).is_none()
                    {
                        let temp = self.temp_offset(depth + i);
                        out.push_str(&format!(
                            "    ldr x0, [x29, #{}]\n    bl ___nexa_retain\n",
                            -(temp as i64)
                        ));
                    }
                }
                let int_regs = ["x0", "x1", "x2", "x3", "x4", "x5"];
                let float_regs = ["d0", "d1", "d2", "d3", "d4", "d5"];
                let mut int_i = 0;
                let mut float_i = 0;
                let mut stack_i = 0;
                for (i, ty) in sig.params.iter().enumerate() {
                    let temp = self.temp_offset(depth + i);
                    match ty {
                        Type::Float => {
                            if float_i < 6 {
                                out.push_str(&format!(
                                    "    ldr {}, [x29, #{}]\n",
                                    float_regs[float_i],
                                    -(temp as i64)
                                ));
                                float_i += 1;
                            } else {
                                out.push_str(&format!("    ldr d0, [x29, #{}]\n", -(temp as i64)));
                                out.push_str(&format!("    str d0, [sp, #{}]\n", stack_i * 8));
                                stack_i += 1;
                            }
                        }
                        _ => {
                            if int_i < 6 {
                                out.push_str(&format!(
                                    "    ldr {}, [x29, #{}]\n",
                                    int_regs[int_i],
                                    -(temp as i64)
                                ));
                                int_i += 1;
                            } else {
                                out.push_str(&format!("    ldr x0, [x29, #{}]\n", -(temp as i64)));
                                out.push_str(&format!("    str x0, [sp, #{}]\n", stack_i * 8));
                                stack_i += 1;
                            }
                        }
                    }
                }
                out.push_str(&format!(
                    "    bl {}\n",
                    Self::action_label(&callee.name, overloads.len(), target)
                ));
                // A void action leaves nothing in x0; a valued action
                // leaves its result in x0 (or d0 for Float), so only
                // zero it for void calls.
                if sig.ret == Type::Void {
                    out.push_str("    mov x0, #0\n");
                }
                return sig.ret.clone();
            }
            Expr::StructLit { name, fields, .. } => {
                // Allocate the block (an 8-byte refcount header plus 8
                // bytes per field) and fill it in field order. The value
                // is the pointer to the first field (block + 8). The block
                // pointer is kept in a temp at depth while the field values
                // are evaluated at depth + 1.
                let nfields = self.analyzed.structs[&name.name].fields.len();
                let size = 8 + 8 * nfields;
                out.push_str(&format!(
                    "    mov x0, #{}\n    bl ___nexa_alloc_struct\n",
                    size
                ));
                let temp = self.temp_offset(depth);
                out.push_str(&format!("    str x0, [x29, #{}]\n", -(temp as i64)));
                for (i, (_, value)) in fields.iter().enumerate() {
                    let field_ty = self.gen_expr(value, depth + 1, out);
                    if field_ty.is_heap()
                        && self.owned_heap_type(value).is_none()
                    {
                        out.push_str(
                            "    str x0, [sp, #-16]!\n    bl ___nexa_retain\n    ldr x0, [sp], #16\n",
                        );
                    }
                    out.push_str(&format!("    ldr x9, [x29, #{}]\n", -(temp as i64)));
                    let off = 8 + 8 * i;
                    if field_ty == Type::Float {
                        out.push_str(&format!("    str d0, [x9, #{}]\n", off));
                    } else {
                        out.push_str(&format!("    str x0, [x9, #{}]\n", off));
                    }
                }
                out.push_str(&format!("    ldr x0, [x29, #{}]\n    add x0, x0, #8\n", -(temp as i64)));
            }
            Expr::EnumLit { args, .. } => {
                let (enum_name, variant) = self
                    .enum_value_of(expr)
                    .expect("EnumLit is an enum value");
                let def = self.analyzed.enums[&enum_name].clone();
                let payload = def
                    .payload_of(&variant)
                    .expect("the analyzer checked the variant exists")
                    .to_vec();
                if payload.is_empty() {
                    // A payload-less variant is its immortal
                    // singleton; the value points at the tag
                    // (label + 8).
                    let label = Self::enum_singleton_label(&result_ty, &variant);
                    out.push_str(&format!(
                        "    adrp x0, {}@PAGE\n    add x0, x0, {}@PAGEOFF\n    add x0, x0, #8\n",
                        label, label
                    ));
                } else {
                    // Allocate the block (refcount header, tag, then
                    // payload words sized by the widest variant) and
                    // fill it in argument order. The value is the
                    // pointer to the tag (block + 8). The block
                    // pointer is kept in a temp at depth while the
                    // arguments are evaluated at depth + 1; borrowed
                    // heap arguments are retained.
                    let tag = def
                        .variants
                        .iter()
                        .position(|v| v.name == variant)
                        .expect("the analyzer checked the variant exists");
                    let size = 8 + 8 * (1 + def.max_payload());
                    out.push_str(&format!(
                        "    mov x0, #{}\n    bl ___nexa_alloc_struct\n",
                        size
                    ));
                    let temp = self.temp_offset(depth);
                    out.push_str(&format!("    str x0, [x29, #{}]\n", -(temp as i64)));
                    out.push_str(&format!(
                        "    mov x9, #{}\n    str x9, [x0, #8]\n",
                        tag
                    ));
                    for (i, arg) in args.iter().enumerate() {
                        let arg_ty = self.gen_expr(arg, depth + 1, out);
                        if arg_ty.is_heap() && self.owned_heap_type(arg).is_none() {
                            out.push_str(
                                "    str x0, [sp, #-16]!\n    bl ___nexa_retain\n    ldr x0, [sp], #16\n",
                            );
                        }
                        out.push_str(&format!("    ldr x9, [x29, #{}]\n", -(temp as i64)));
                        let off = 16 + 8 * i;
                        if arg_ty == Type::Float {
                            out.push_str(&format!("    str d0, [x9, #{}]\n", off));
                        } else {
                            out.push_str(&format!("    str x0, [x9, #{}]\n", off));
                        }
                    }
                    out.push_str(&format!(
                        "    ldr x0, [x29, #{}]\n    add x0, x0, #8\n",
                        -(temp as i64)
                    ));
                }
            }
            Expr::Field { base, field, .. } => {
                if let Some((_, variant)) = self.enum_value_of(expr) {
                    let label = Self::enum_singleton_label(&result_ty, &variant);
                    out.push_str(&format!(
                        "    adrp x0, {}@PAGE\n    add x0, x0, {}@PAGEOFF\n    add x0, x0, #8\n",
                        label, label
                    ));
                    return result_ty;
                }
                let base_ty = self.gen_expr(base, depth, out);
                let (field_index, field_ty) = self.field_info(&base_ty, &field.name);
                let off = 8 * field_index;
                if self.owned_heap_type(base).is_some() {
                    // The base is a fresh struct literal: load the field,
                    // then release the base (it is a temporary). The base
                    // pointer is kept in x9, and the field value is saved
                    // in a temp across the release call.
                    out.push_str("    mov x9, x0\n");
                    let temp = self.temp_offset(depth);
                    if field_ty == Type::Float {
                        out.push_str(&format!("    ldr d0, [x9, #{}]\n", off));
                        out.push_str(&format!("    str d0, [x29, #{}]\n", -(temp as i64)));
                        out.push_str("    mov x0, x9\n");
                        self.emit_release_x0(&base_ty, out);
                        out.push_str(&format!("    ldr d0, [x29, #{}]\n", -(temp as i64)));
                    } else {
                        out.push_str(&format!("    ldr x0, [x9, #{}]\n", off));
                        out.push_str(&format!("    str x0, [x29, #{}]\n", -(temp as i64)));
                        if field_ty.is_heap() {
                            // A heap field whose only owner is the base
                            // is retained first, so the base release
                            // cannot free the value being loaded. The
                            // retain call clobbers x9, so the base is
                            // saved in 16 bytes of stack (keeping the
                            // stack aligned) and restored afterwards.
                            out.push_str("    str x9, [sp, #-16]!\n");
                            out.push_str(&format!(
                                "    ldr x0, [x29, #{}]\n    bl ___nexa_retain\n",
                                -(temp as i64)
                            ));
                            out.push_str("    ldr x9, [sp], #16\n");
                        }
                        out.push_str("    mov x0, x9\n");
                        self.emit_release_x0(&base_ty, out);
                        out.push_str(&format!("    ldr x0, [x29, #{}]\n", -(temp as i64)));
                    }
                } else if field_ty == Type::Float {
                    out.push_str(&format!("    ldr d0, [x0, #{}]\n", off));
                } else {
                    out.push_str(&format!("    ldr x0, [x0, #{}]\n", off));
                }
            }
            Expr::Array { elements, .. } => {
                // Heap layout: a 24-byte header (len, capacity,
                // refcount) before the element data, exactly like
                // strings. The value is the data pointer, so `len()`
                // reads the same slot. A fresh literal starts at
                // refcount 1.
                let elem_ty = match &result_ty {
                    Type::Array(elem) => (**elem).clone(),
                    _ => unreachable!("array literal must have an array type"),
                };
                for (i, element) in elements.iter().enumerate() {
                    let ty = self.gen_expr(element, depth + i, out);
                    let temp = self.temp_offset(depth + i);
                    store_temp(out, &ty, temp);
                }
                let n = elements.len();
                out.push_str(&format!("    mov x0, #{}\n    bl _malloc\n", 24 + n * 8));
                out.push_str(&format!("    mov x9, #{}\n    str x9, [x0]\n", n));
                out.push_str(&format!("    mov x9, #{}\n    str x9, [x0, #8]\n", n));
                out.push_str("    mov x9, #1\n    str x9, [x0, #16]\n");
                for i in 0..n {
                    let temp = self.temp_offset(depth + i);
                    if elem_ty == Type::Float {
                        out.push_str(&format!(
                            "    ldr d0, [x29, #{}]\n    str d0, [x0, #{}]\n",
                            -(temp as i64),
                            24 + i * 8
                        ));
                    } else {
                        // A borrowed heap element (a variable, a field,
                        // an element) gains a second owner in the array:
                        // retain it. A fresh heap value is transferred
                        // as-is. The block pointer lives in x0, so it is
                        // saved across the retain call (a 16-byte push,
                        // so the stack stays aligned; ___nexa_retain is a
                        // leaf that makes no calls).
                        if elem_ty.is_heap()
                            && self.owned_heap_type(&elements[i]).is_none()
                        {
                            out.push_str("    str x0, [sp, #-16]!\n");
                            out.push_str(&format!(
                                "    ldr x0, [x29, #{}]\n    bl ___nexa_retain\n",
                                -(temp as i64)
                            ));
                            out.push_str("    ldr x0, [sp], #16\n");
                        }
                        out.push_str(&format!(
                            "    ldr x9, [x29, #{}]\n    str x9, [x0, #{}]\n",
                            -(temp as i64),
                            24 + i * 8
                        ));
                    }
                }
                out.push_str("    add x0, x0, #24\n");
            }
            Expr::Index { base, index, .. } => {
                // Bounds-checked element load: the length lives in the
                // header at -24. A negative index or one past the end traps
                // with "index out of bounds" instead of reading memory.
                let elem_ty = result_ty.clone();
                let base_ty = self.gen_expr(base, depth, out);
                let base_temp = self.temp_offset(depth);
                store_temp(out, &base_ty, base_temp);
                let _index_ty = self.gen_expr(index, depth + 1, out);
                let index_temp = self.temp_offset(depth + 1);
                store_temp(out, &Type::Int, index_temp);
                let bounds = self.label("bounds");
                let done = self.label("index_ok");
                out.push_str(&format!("    ldr x0, [x29, #{}]\n", -(index_temp as i64)));
                out.push_str("    cmp x0, #0\n");
                out.push_str(&format!("    b.lt {}\n", bounds));
                out.push_str(&format!("    ldr x9, [x29, #{}]\n", -(base_temp as i64)));
                out.push_str("    ldr x10, [x9, #-24]\n");
                out.push_str("    cmp x0, x10\n");
                out.push_str(&format!("    b.hs {}\n", bounds));
                if elem_ty == Type::Float {
                    out.push_str("    ldr d0, [x9, x0, lsl #3]\n");
                } else {
                    out.push_str("    ldr x0, [x9, x0, lsl #3]\n");
                }
                if self.owned_heap_type(base).is_some() {
                    // The base is a fresh array literal: the element is
                    // loaded, then the base is released (it is a
                    // temporary). The base pointer is kept in x9, and the
                    // element is saved in the index temp across the
                    // release call.
                    if elem_ty == Type::Float {
                        out.push_str(&format!("    str d0, [x29, #{}]\n", -(index_temp as i64)));
                        out.push_str("    mov x0, x9\n");
                        self.emit_release_x0(&base_ty, out);
                        out.push_str(&format!("    ldr d0, [x29, #{}]\n", -(index_temp as i64)));
                    } else {
                        out.push_str(&format!("    str x0, [x29, #{}]\n", -(index_temp as i64)));
                        if elem_ty.is_heap() {
                            // A heap element whose only owner is the base
                            // is retained first, so the base release
                            // cannot free the value being loaded. The
                            // retain call clobbers x9, so the base is
                            // reloaded from its temp afterwards.
                            out.push_str(&format!(
                                "    ldr x0, [x29, #{}]\n    bl ___nexa_retain\n",
                                -(index_temp as i64)
                            ));
                            out.push_str(&format!(
                                "    ldr x9, [x29, #{}]\n",
                                -(base_temp as i64)
                            ));
                        }
                        out.push_str("    mov x0, x9\n");
                        self.emit_release_x0(&base_ty, out);
                        out.push_str(&format!("    ldr x0, [x29, #{}]\n", -(index_temp as i64)));
                    }
                }
                out.push_str(&format!("    b {}\n", done));
                out.push_str(&format!("{}:\n", bounds));
                self.emit_runtime_error(out, ".Lerr_index", expr.span());
                out.push_str(&format!("{}:\n", done));
            }
        }
        result_ty
    }
}


fn store_x0(out: &mut String, ty: &Type, off: usize) {
    if *ty == Type::Float {
        out.push_str(&format!("    str d0, [x29, #{}]\n", -(off as i64)));
    } else {
        out.push_str(&format!("    str x0, [x29, #{}]\n", -(off as i64)));
    }
}

fn store_temp(out: &mut String, ty: &Type, off: usize) {
    store_x0(out, ty, off)
}

/// Load a 64-bit immediate into `reg`. Small values use one `mov`;
/// larger values are built with `movz`/`movk` (skipping zero 16-bit
/// chunks). `movz` with a nonzero shift covers the top chunk.
fn emit_mov_imm(out: &mut String, reg: &str, value: i64) {
    let v = value as u64;
    if v <= 0xffff {
        out.push_str(&format!("    mov {}, #{}\n", reg, v));
        return;
    }
    // Find the lowest nonzero 16-bit chunk; movz it, then movk the rest.
    let chunks = [
        (v & 0xffff) as u16,
        ((v >> 16) & 0xffff) as u16,
        ((v >> 32) & 0xffff) as u16,
        ((v >> 48) & 0xffff) as u16,
    ];
    let mut first = true;
    for (i, c) in chunks.iter().enumerate() {
        if *c == 0 {
            continue;
        }
        if first {
            if i == 0 {
                out.push_str(&format!("    mov {}, #{}\n", reg, c));
            } else {
                out.push_str(&format!("    movz {}, #{}, lsl #{}\n", reg, c, i * 16));
            }
            first = false;
        } else {
            out.push_str(&format!("    movk {}, #{}, lsl #{}\n", reg, c, i * 16));
        }
    }
    if first {
        // value was 0 (all chunks zero).
        out.push_str(&format!("    mov {}, #0\n", reg));
    }
}

fn emit_bytes(out: &mut String, bytes: &[u8]) {
    for chunk in bytes.chunks(16) {
        out.push_str("    .byte ");
        for (i, b) in chunk.iter().enumerate() {
            if i > 0 {
                out.push_str(", ");
            }
            out.push_str(&b.to_string());
        }
        out.push('\n');
    }
}

fn max_expr_depth_program(program: &Program) -> usize {
    let mut max = 0;
    for stmt in &program.statements {
        max = max.max(max_stmt_depth(stmt));
    }
    max
}

fn max_stmt_depth(stmt: &Stmt) -> usize {
    match stmt {
        Stmt::Import { .. } | Stmt::StructDecl { .. } | Stmt::EnumDecl { .. } => 0,
        Stmt::Match { target, arms, .. } => {
            let mut m = max_expr_depth(target);
            for arm in arms {
                for s in &arm.body.statements {
                    m = m.max(max_stmt_depth(s));
                }
            }
            m
        }
        Stmt::Let { value, .. }
        | Stmt::Var { value, .. }
        | Stmt::Const { value, .. }
        | Stmt::Expr(value) => max_expr_depth(value),
        Stmt::Assign { target, value, .. } => match target {
            Expr::Field { .. } => {
                (1 + max_expr_depth(value)).max(max_expr_depth(target))
            }
            Expr::Index { .. } => {
                // gen_index_assign evaluates the base at depth, the index
                // at depth+1 and the value at depth+2.
                (2 + max_expr_depth(value)).max(max_expr_depth(target))
            }
            _ => max_expr_depth(value),
        },
        Stmt::Return { value, .. } => value.as_ref().map_or(0, max_expr_depth),
        Stmt::If {
            condition,
            then_branch,
            else_branch,
            ..
        } => {
            let mut m = max_expr_depth(condition);
            for s in &then_branch.statements {
                m = m.max(max_stmt_depth(s));
            }
            if let Some(b) = else_branch {
                for s in &b.statements {
                    m = m.max(max_stmt_depth(s));
                }
            }
            m
        }
        Stmt::While {
            condition, body, ..
        } => {
            let mut m = max_expr_depth(condition);
            for s in &body.statements {
                m = m.max(max_stmt_depth(s));
            }
            m
        }
        Stmt::Repeat { count, body, .. } => {
            let mut m = max_expr_depth(count);
            for s in &body.statements {
                m = m.max(max_stmt_depth(s));
            }
            m
        }
        Stmt::For { iterable, body, .. } => {
            let mut m = max_expr_depth(iterable);
            for s in &body.statements {
                m = m.max(max_stmt_depth(s));
            }
            m
        }
        Stmt::Break { .. } | Stmt::Continue { .. } => 0,
        Stmt::Action { body, .. } => {
            let mut m = 0;
            for s in &body.statements {
                m = m.max(max_stmt_depth(s));
            }
            m
        }
        Stmt::UiApp { app, .. } => max_ui_app_depth(app),
    }
}

fn max_ui_app_depth(app: &UiApp) -> usize {
    let mut m = 0;
    for state in &app.states {
        m = m.max(max_expr_depth(&state.value));
    }
    if let Some(window) = &app.window {
        for item in &window.items {
            m = m.max(max_ui_item_depth(item));
        }
    }
    m
}

fn max_ui_item_depth(item: &UiItem) -> usize {
    match item {
        UiItem::Property(prop) => prop
            .args
            .iter()
            .map(max_expr_depth)
            .max()
            .unwrap_or(0),
        UiItem::Component(comp) => max_ui_component_depth(comp),
        UiItem::EventHandler(handler) => handler
            .body
            .statements
            .iter()
            .map(max_stmt_depth)
            .max()
            .unwrap_or(0),
        UiItem::ChangeHandler(handler) => handler
            .body
            .statements
            .iter()
            .map(max_stmt_depth)
            .max()
            .unwrap_or(0),
    }
}

fn max_ui_component_depth(comp: &UiComponent) -> usize {
    match comp {
        UiComponent::Layout { items, .. } => items
            .iter()
            .map(max_ui_item_depth)
            .max()
            .unwrap_or(0),
        UiComponent::Text { value, props, .. } => {
            let mut m = max_expr_depth(value);
            for prop in props {
                for arg in &prop.args {
                    m = m.max(max_expr_depth(arg));
                }
            }
            m
        }
        UiComponent::Image { source: value, .. } => max_expr_depth(value),
        UiComponent::Button {
            label,
            handler,
            props,
            ..
        } => {
            let mut m = max_expr_depth(label);
            for prop in props {
                for arg in &prop.args {
                    m = m.max(max_expr_depth(arg));
                }
            }
            if let Some(h) = handler {
                m = m.max(
                    h.body
                        .statements
                        .iter()
                        .map(max_stmt_depth)
                        .max()
                        .unwrap_or(0),
                );
            }
            m
        }
        UiComponent::TextField {
            bound, handler, ..
        } => {
            let mut m = max_expr_depth(bound);
            if let Some(h) = handler {
                m = m.max(
                    h.body
                        .statements
                        .iter()
                        .map(max_stmt_depth)
                        .max()
                        .unwrap_or(0),
                );
            }
            m
        }
        UiComponent::Checkbox {
            label,
            bound,
            handler,
            ..
        } => {
            let mut m = max_expr_depth(bound);
            if let Some(label) = label {
                m = m.max(max_expr_depth(label));
            }
            if let Some(h) = handler {
                m = m.max(
                    h.body
                        .statements
                        .iter()
                        .map(max_stmt_depth)
                        .max()
                        .unwrap_or(0),
                );
            }
            m
        }
        UiComponent::Spacer { .. } | UiComponent::Divider { .. } => 0,
        UiComponent::ForEach { items, template, .. } => {
            let mut m = max_expr_depth(items);
            for item in template {
                m = m.max(max_ui_item_depth(item));
            }
            m
        }
        UiComponent::If {
            cond,
            then_items,
            else_items,
            ..
        } => {
            let mut m = max_expr_depth(cond);
            for item in then_items.iter().chain(else_items.iter()) {
                m = m.max(max_ui_item_depth(item));
            }
            m
        }
        UiComponent::Tabs { bound, labels, .. } => {
            max_expr_depth(bound).max(max_expr_depth(labels))
        }
    }
}

fn max_expr_depth(expr: &Expr) -> usize {
    match expr {
        Expr::Literal { .. } | Expr::Variable { .. } => 0,
        Expr::Unary { expr, .. } => max_expr_depth(expr),
        Expr::Binary { left, right, .. } => 1 + max_expr_depth(left).max(max_expr_depth(right)),
        Expr::Index { base, index, .. } => {
            1 + max_expr_depth(base).max(max_expr_depth(index))
        }
        Expr::Array { elements, .. } => {
            let mut m = elements.len();
            for (i, e) in elements.iter().enumerate() {
                m = m.max(i + max_expr_depth(e));
            }
            m
        }
        Expr::Call { args, .. } => {
            let mut m = args.len();
            for (i, a) in args.iter().enumerate() {
                m = m.max(i + max_expr_depth(a));
            }
            m
        }
        Expr::StructLit { fields, .. } => {
            // The block pointer sits in a temp at depth while the field
            // values are evaluated at depth + 1.
            1 + fields
                .iter()
                .map(|(_, v)| max_expr_depth(v))
                .max()
                .unwrap_or(0)
        }
        Expr::Field { base, .. } => {
            // A fresh struct literal as the base needs a temp to save the
            // field value across the base's release.
            1 + max_expr_depth(base)
        }
        Expr::EnumLit { args, .. } => {
            // The block pointer sits in a temp at depth while the
            // payload arguments are evaluated at depth + 1.
            1 + args.iter().map(max_expr_depth).max().unwrap_or(0)
        }
    }
}

fn max_call_stack_args(program: &Program) -> usize {
    let mut max = 0;
    for stmt in &program.statements {
        max = max.max(max_call_stmt(stmt));
    }
    max
}

fn max_call_stmt(stmt: &Stmt) -> usize {
    match stmt {
        Stmt::Import { .. } | Stmt::StructDecl { .. } | Stmt::EnumDecl { .. } => 0,
        Stmt::Match { target, arms, .. } => {
            let mut m = max_call_expr(target);
            for arm in arms {
                for s in &arm.body.statements {
                    m = m.max(max_call_stmt(s));
                }
            }
            m
        }
        Stmt::Let { value, .. }
        | Stmt::Var { value, .. }
        | Stmt::Const { value, .. }
        | Stmt::Expr(value) => max_call_expr(value),
        Stmt::Assign { target, value, .. } => {
            max_call_expr(value).max(max_call_expr(target))
        }
        Stmt::Return { value, .. } => value.as_ref().map_or(0, max_call_expr),
        Stmt::If {
            condition,
            then_branch,
            else_branch,
            ..
        } => {
            let mut m = max_call_expr(condition);
            for s in &then_branch.statements {
                m = m.max(max_call_stmt(s));
            }
            if let Some(b) = else_branch {
                for s in &b.statements {
                    m = m.max(max_call_stmt(s));
                }
            }
            m
        }
        Stmt::While {
            condition, body, ..
        } => {
            let mut m = max_call_expr(condition);
            for s in &body.statements {
                m = m.max(max_call_stmt(s));
            }
            m
        }
        Stmt::Repeat { count, body, .. } => {
            let mut m = max_call_expr(count);
            for s in &body.statements {
                m = m.max(max_call_stmt(s));
            }
            m
        }
        Stmt::For { iterable, body, .. } => {
            let mut m = max_call_expr(iterable);
            for s in &body.statements {
                m = m.max(max_call_stmt(s));
            }
            m
        }
        Stmt::Break { .. } | Stmt::Continue { .. } => 0,
        Stmt::Action { body, .. } => {
            let mut m = 0;
            for s in &body.statements {
                m = m.max(max_call_stmt(s));
            }
            m
        }
        Stmt::UiApp { app, .. } => max_call_ui_app(app),
    }
}

fn max_call_ui_app(app: &UiApp) -> usize {
    let mut m = 0;
    for state in &app.states {
        m = m.max(max_call_expr(&state.value));
    }
    if let Some(window) = &app.window {
        for item in &window.items {
            m = m.max(max_call_ui_item(item));
        }
    }
    m
}

fn max_call_ui_item(item: &UiItem) -> usize {
    match item {
        UiItem::Property(prop) => prop
            .args
            .iter()
            .map(max_call_expr)
            .max()
            .unwrap_or(0),
        UiItem::Component(comp) => max_call_ui_component(comp),
        UiItem::EventHandler(handler) => handler
            .body
            .statements
            .iter()
            .map(max_call_stmt)
            .max()
            .unwrap_or(0),
        UiItem::ChangeHandler(handler) => handler
            .body
            .statements
            .iter()
            .map(max_call_stmt)
            .max()
            .unwrap_or(0),
    }
}

fn max_call_ui_component(comp: &UiComponent) -> usize {
    match comp {
        UiComponent::Layout { items, .. } => items
            .iter()
            .map(max_call_ui_item)
            .max()
            .unwrap_or(0),
        UiComponent::Text { value, props, .. } => {
            let mut m = max_call_expr(value);
            for prop in props {
                for arg in &prop.args {
                    m = m.max(max_call_expr(arg));
                }
            }
            m
        }
        UiComponent::Image { source: value, .. } => max_call_expr(value),
        UiComponent::Button {
            label,
            handler,
            props,
            ..
        } => {
            let mut m = max_call_expr(label);
            for prop in props {
                for arg in &prop.args {
                    m = m.max(max_call_expr(arg));
                }
            }
            if let Some(h) = handler {
                m = m.max(
                    h.body
                        .statements
                        .iter()
                        .map(max_call_stmt)
                        .max()
                        .unwrap_or(0),
                );
            }
            m
        }
        UiComponent::TextField {
            bound, handler, ..
        } => {
            let mut m = max_call_expr(bound);
            if let Some(h) = handler {
                m = m.max(
                    h.body
                        .statements
                        .iter()
                        .map(max_call_stmt)
                        .max()
                        .unwrap_or(0),
                );
            }
            m
        }
        UiComponent::Checkbox {
            label,
            bound,
            handler,
            ..
        } => {
            let mut m = max_call_expr(bound);
            if let Some(label) = label {
                m = m.max(max_call_expr(label));
            }
            if let Some(h) = handler {
                m = m.max(
                    h.body
                        .statements
                        .iter()
                        .map(max_call_stmt)
                        .max()
                        .unwrap_or(0),
                );
            }
            m
        }
        UiComponent::Spacer { .. } | UiComponent::Divider { .. } => 0,
        UiComponent::ForEach { items, template, .. } => {
            let mut m = max_call_expr(items);
            for item in template {
                m = m.max(max_call_ui_item(item));
            }
            m
        }
        UiComponent::If {
            cond,
            then_items,
            else_items,
            ..
        } => {
            let mut m = max_call_expr(cond);
            for item in then_items.iter().chain(else_items.iter()) {
                m = m.max(max_call_ui_item(item));
            }
            m
        }
        UiComponent::Tabs { bound, labels, .. } => {
            max_call_expr(bound).max(max_call_expr(labels))
        }
    }
}

fn max_call_expr(expr: &Expr) -> usize {
    match expr {
        Expr::Call { args, .. } => {
            let mut m = args.len();
            for a in args {
                m = m.max(max_call_expr(a));
            }
            m
        }
        Expr::Unary { expr, .. } => max_call_expr(expr),
        Expr::Binary { left, right, .. } => max_call_expr(left).max(max_call_expr(right)),
        Expr::StructLit { fields, .. } => fields
            .iter()
            .map(|(_, v)| max_call_expr(v))
            .max()
            .unwrap_or(0),
        Expr::EnumLit { args, .. } => args.iter().map(max_call_expr).max().unwrap_or(0),
        Expr::Field { base, .. } => max_call_expr(base),
        Expr::Index { base, index, .. } => {
            max_call_expr(base).max(max_call_expr(index))
        }
        Expr::Array { elements, .. } => elements
            .iter()
            .map(max_call_expr)
            .max()
            .unwrap_or(0),
        _ => 0,
    }
}

#[derive(Debug, Clone, PartialEq)]
enum ConstVal {
    Int(i64),
    Float(f64),
    Bool(bool),
    Str(String),
}

/// Evaluate a pure expression at compile time. Returns `None` for anything
/// that is not a constant (variables, calls) or whose evaluation could trap
/// (integer division/modulo by zero or overflow, which the runtime reports
/// as an error and must keep trapping).
fn const_eval(expr: &Expr) -> Option<ConstVal> {
    match expr {
        Expr::Literal { lit, .. } => Some(match lit {
            Literal::Int(v) => ConstVal::Int(*v),
            Literal::Float(v) => ConstVal::Float(*v),
            Literal::Str(v) => ConstVal::Str(v.clone()),
            Literal::Bool(v) => ConstVal::Bool(*v),
        }),
        Expr::Unary { op, expr, .. } => {
            let v = const_eval(expr)?;
            match (op, v) {
                (UnaryOp::Negate, ConstVal::Int(v)) => Some(ConstVal::Int(v.checked_neg()?)),
                (UnaryOp::Negate, ConstVal::Float(v)) => Some(ConstVal::Float(-v)),
                (UnaryOp::Not, ConstVal::Bool(v)) => Some(ConstVal::Bool(!v)),
                _ => None,
            }
        }
        Expr::Binary { left, op, right, .. } => {
            if *op == BinaryOp::And {
                return match (const_eval(left)?, const_eval(right)?) {
                    (ConstVal::Bool(a), ConstVal::Bool(b)) => Some(ConstVal::Bool(a && b)),
                    _ => None,
                };
            }
            if *op == BinaryOp::Or {
                return match (const_eval(left)?, const_eval(right)?) {
                    (ConstVal::Bool(a), ConstVal::Bool(b)) => Some(ConstVal::Bool(a || b)),
                    _ => None,
                };
            }
            let l = const_eval(left)?;
            let r = const_eval(right)?;
            match (l, r) {
                (ConstVal::Int(a), ConstVal::Int(b)) => match op {
                    BinaryOp::Add => Some(ConstVal::Int(a.checked_add(b)?)),
                    BinaryOp::Sub => Some(ConstVal::Int(a.checked_sub(b)?)),
                    BinaryOp::Mul => Some(ConstVal::Int(a.checked_mul(b)?)),
                    BinaryOp::Div => Some(ConstVal::Int(a.checked_div(b)?)),
                    BinaryOp::Mod => Some(ConstVal::Int(a.checked_rem(b)?)),
                    BinaryOp::Equal => Some(ConstVal::Bool(a == b)),
                    BinaryOp::NotEqual => Some(ConstVal::Bool(a != b)),
                    BinaryOp::Less => Some(ConstVal::Bool(a < b)),
                    BinaryOp::LessEq => Some(ConstVal::Bool(a <= b)),
                    BinaryOp::Greater => Some(ConstVal::Bool(a > b)),
                    BinaryOp::GreaterEq => Some(ConstVal::Bool(a >= b)),
                    _ => None,
                },
                (ConstVal::Float(a), ConstVal::Float(b)) => match op {
                    BinaryOp::Add => Some(ConstVal::Float(a + b)),
                    BinaryOp::Sub => Some(ConstVal::Float(a - b)),
                    BinaryOp::Mul => Some(ConstVal::Float(a * b)),
                    BinaryOp::Div => Some(ConstVal::Float(a / b)),
                    BinaryOp::Mod => Some(ConstVal::Float(a % b)),
                    BinaryOp::Equal => Some(ConstVal::Bool(a == b)),
                    BinaryOp::NotEqual => Some(ConstVal::Bool(a != b)),
                    BinaryOp::Less => Some(ConstVal::Bool(a < b)),
                    BinaryOp::LessEq => Some(ConstVal::Bool(a <= b)),
                    BinaryOp::Greater => Some(ConstVal::Bool(a > b)),
                    BinaryOp::GreaterEq => Some(ConstVal::Bool(a >= b)),
                    _ => None,
                },
                (ConstVal::Bool(a), ConstVal::Bool(b)) => match op {
                    BinaryOp::Equal => Some(ConstVal::Bool(a == b)),
                    BinaryOp::NotEqual => Some(ConstVal::Bool(a != b)),
                    _ => None,
                },
                (ConstVal::Str(a), ConstVal::Str(b)) => match op {
                    BinaryOp::Add => Some(ConstVal::Str(format!("{}{}", a, b))),
                    BinaryOp::Equal => Some(ConstVal::Bool(a == b)),
                    BinaryOp::NotEqual => Some(ConstVal::Bool(a != b)),
                    _ => None,
                },
                _ => None,
            }
        }
        _ => None,
    }
}

/// Swap a comparison's operands (used when the constant is on the left).

fn runtime_asm() -> &'static str {
    r#"
.globl ___nexa_runtime_error
___nexa_runtime_error:
    // x0 = message, x1 = location prefix ("file:line:col: "), both
    // NUL-terminated. Prints "<location><message>" to stderr (fd 2),
    // then exit(1). Never returns, so it preserves nothing; x19/x20
    // hold the pointers across the libc calls (callee-saved there).
    mov x19, x0
    mov x20, x1
    mov x0, x20
    bl _strlen
    mov x2, x0
    mov x1, x20
    mov x0, #2
    bl _write
    mov x0, x19
    bl _strlen
    mov x2, x0
    mov x1, x19
    mov x0, #2
    bl _write
    mov x0, #1
    bl _exit

.globl ___nexa_div
___nexa_div:
    // x0 = a, x1 = b, x2 = error location. Returns a / b. Traps on b == 0 and on
    // a == i64::MIN with b == -1 (the quotient overflows).
    cbz x1, .Ldiv_zero
    mov x9, #-1
    cmp x1, x9
    b.ne .Ldiv_ok
    movz x9, #0x8000, lsl #48
    cmp x0, x9
    b.eq .Ldiv_overflow
.Ldiv_ok:
    sdiv x0, x0, x1
    ret
.Ldiv_zero:
    mov x1, x2
    adrp x0, .Lerr_div_zero@PAGE
    add x0, x0, .Lerr_div_zero@PAGEOFF
    bl ___nexa_runtime_error
.Ldiv_overflow:
    mov x1, x2
    adrp x0, .Lerr_div_overflow@PAGE
    add x0, x0, .Lerr_div_overflow@PAGEOFF
    bl ___nexa_runtime_error

.globl ___nexa_mod
___nexa_mod:
    // x0 = a, x1 = b, x2 = error location. Returns a % b (a - (a / b) * b). Traps on b == 0
    // and on a == i64::MIN with b == -1.
    cbz x1, .Lmod_zero
    mov x9, #-1
    cmp x1, x9
    b.ne .Lmod_ok
    movz x9, #0x8000, lsl #48
    cmp x0, x9
    b.eq .Lmod_overflow
.Lmod_ok:
    sdiv x9, x0, x1
    msub x0, x9, x1, x0
    ret
.Lmod_zero:
    mov x1, x2
    adrp x0, .Lerr_div_zero@PAGE
    add x0, x0, .Lerr_div_zero@PAGEOFF
    bl ___nexa_runtime_error
.Lmod_overflow:
    mov x1, x2
    adrp x0, .Lerr_div_overflow@PAGE
    add x0, x0, .Lerr_div_overflow@PAGEOFF
    bl ___nexa_runtime_error


.globl ___nexa_str_eq
___nexa_str_eq:
    // x0 = a, x1 = b. Returns 1 when the strings are equal, else 0.
    // Save the link register first: the nested `bl _strcmp` overwrites
    // x30, so returning without saving it would loop forever.
    str x30, [sp, #-16]!
    bl _strcmp
    cmp w0, #0
    cset x0, eq
    ldr x30, [sp], #16
    ret

.globl ___nexa_concat
___nexa_concat:
    // x0 = a, x1 = b (data pointers; a 24-byte header holds len, cap,
    // refcount at -24, -16, -8), x2 = error location. Returns a fresh
    // string with spare capacity for future appends and a reference
    // count of 1; inputs are never mutated, so aliasing is safe.
    // x19 = a, x20 = b, x21 = len(a), x22 = len(b), x23 = total,
    // x24 = cap, x25 = block, x26 = error location.
    stp x29, x30, [sp, #-16]!
    mov x29, sp
    stp x19, x20, [sp, #-16]!
    stp x21, x22, [sp, #-16]!
    stp x23, x24, [sp, #-16]!
    stp x25, x26, [sp, #-16]!
    mov x19, x0
    mov x20, x1
    mov x26, x2
    ldr x21, [x19, #-24]
    ldr x22, [x20, #-24]
    adds x23, x21, x22
    b.vs .Lconcat_overflow
    adds x24, x23, x23
    b.vs .Lconcat_overflow
    cmp x24, #16
    b.hs .Lconcat_cap_ok
    mov x24, #16
.Lconcat_cap_ok:
    adds x0, x24, #25
    b.vs .Lconcat_overflow
    bl _malloc
    cbz x0, .Lconcat_oom
    mov x25, x0
    str x23, [x25]
    str x24, [x25, #8]
    mov x9, #1
    str x9, [x25, #16]
    add x0, x25, #24
    mov x1, x19
    mov x2, x21
    bl _memcpy
    add x0, x25, x21
    add x0, x0, #24
    mov x1, x20
    mov x2, x22
    bl _memcpy
    add x9, x23, #24
    mov x10, #0
    strb w10, [x25, x9]
    add x0, x25, #24
    ldp x25, x26, [sp], #16
    ldp x23, x24, [sp], #16
    ldp x21, x22, [sp], #16
    ldp x19, x20, [sp], #16
    ldp x29, x30, [sp], #16
    ret
.Lconcat_overflow:
    mov x1, x26
    adrp x0, .Lerr_str_size@PAGE
    add x0, x0, .Lerr_str_size@PAGEOFF
    bl ___nexa_runtime_error
.Lconcat_oom:
    mov x1, x26
    adrp x0, .Lerr_oom@PAGE
    add x0, x0, .Lerr_oom@PAGEOFF
    bl ___nexa_runtime_error

.globl ___nexa_retain
___nexa_retain:
    // Increments the reference count at [x0 - 8]. A count of 0 means the
    // string is immortal (a literal in .data) and is never counted.
    // Null-safe.
    cbz x0, .Lretain_done
    ldr x9, [x0, #-8]
    cbz x9, .Lretain_done
    add x9, x9, #1
    str x9, [x0, #-8]
.Lretain_done:
    ret

.globl ___nexa_release
___nexa_release:
    // Decrements the reference count at [x0 - 8]; when it reaches 0 the
    // 24-byte header and the data are freed. A count of 0 means the string
    // is immortal (a literal). Null-safe.
    cbz x0, .Lrelease_done
    ldr x9, [x0, #-8]
    cbz x9, .Lrelease_done
    sub x9, x9, #1
    str x9, [x0, #-8]
    cbnz x9, .Lrelease_done
    sub x0, x0, #24
    b _free
.Lrelease_done:
    ret

.globl ___nexa_alloc_struct
___nexa_alloc_struct:
    // x0 = block size in bytes (8-byte refcount header + 8 per field).
    // Returns the block pointer; the refcount at [x0] is set to 1. The
    // struct value is the pointer to the first field (block + 8), so the
    // refcount of a struct value lives at [ptr - 8], like a string's.
    str x30, [sp, #-16]!
    bl _malloc
    mov x9, #1
    str x9, [x0]
    ldr x30, [sp], #16
    ret

.globl ___nexa_str_append
___nexa_str_append:
    // x0 = address of the slot holding the string, x1 = string to
    // append, x2 = error location. Appends in place when the buffer is
    // uniquely owned and has room; otherwise allocates a fresh string
    // (via ___nexa_concat) and stores it in the slot.
    // x19 = slot, x20 = append, x21 = current, x22 = len(current),
    // x23 = cap(current), x24 = refcount, x25 = len(append),
    // x26 = error location.
    stp x29, x30, [sp, #-16]!
    mov x29, sp
    stp x19, x20, [sp, #-16]!
    stp x21, x22, [sp, #-16]!
    stp x23, x24, [sp, #-16]!
    stp x25, x26, [sp, #-16]!
    mov x19, x0
    mov x20, x1
    mov x26, x2
    ldr x21, [x19]
    ldr x22, [x21, #-24]
    ldr x23, [x21, #-16]
    ldr x24, [x21, #-8]
    ldr x25, [x20, #-24]
    cmp x24, #1
    b.ne .Lappend_fresh
    adds x9, x22, x25
    b.vs .Lappend_overflow
    cmp x23, x9
    b.lo .Lappend_fresh
    add x0, x21, x22
    mov x1, x20
    mov x2, x25
    bl _memcpy
    add x9, x22, x25
    mov x10, #0
    strb w10, [x21, x9]
    str x9, [x21, #-24]
    b .Lappend_done
.Lappend_fresh:
    mov x0, x21
    mov x1, x20
    mov x2, x26
    bl ___nexa_concat
    str x0, [sp, #-16]!
    mov x0, x21
    bl ___nexa_release
    ldr x0, [sp], #16
    str x0, [x19]
.Lappend_done:
    ldp x25, x26, [sp], #16
    ldp x23, x24, [sp], #16
    ldp x21, x22, [sp], #16
    ldp x19, x20, [sp], #16
    ldp x29, x30, [sp], #16
    ret
.Lappend_overflow:
    mov x1, x26
    adrp x0, .Lerr_str_size@PAGE
    add x0, x0, .Lerr_str_size@PAGEOFF
    bl ___nexa_runtime_error

___nexa_print_int:
    stp x29, x30, [sp, #-16]!
    mov x29, sp
    mov x1, x0
    adrp x0, .LC_fmt_int@PAGE
    add x0, x0, .LC_fmt_int@PAGEOFF
    bl _printf
    ldp x29, x30, [sp], #16
    ret

___nexa_format_float:
    // x0 = a 48-byte buffer, d0 = the double. Format with
    // snprintf("%.17g") into the buffer, then append ".0" when the text
    // has no '.', exponent or nan/inf marker, so whole-valued floats
    // print as "4.0" not "4" (%.17g alone strips the decimal point).
    // The buffer is NUL-terminated. Used by ___nexa_print_float and by
    // the per-struct print helpers for float fields.
    stp x19, x30, [sp, #-16]!
    mov x19, x0
    mov x1, #48
    adrp x2, .LC_fmt_float_plain@PAGE
    add x2, x2, .LC_fmt_float_plain@PAGEOFF
    bl _snprintf
    // w0 = the length that would have been written (or negative on
    // failure). Leave the buffer as-is when truncated or on failure.
    cmp w0, #45
    b.hi .Lfmt_float_done
    // Scan buf[0..w0] for '.', 'e', 'E', 'n' (nan) or 'i' (inf).
    mov w1, #0
.Lfmt_float_scan:
    cmp w1, w0
    b.hs .Lfmt_float_append
    add x3, x19, x1
    ldrb w2, [x3]
    cmp w2, #'.'
    b.eq .Lfmt_float_done
    cmp w2, #'e'
    b.eq .Lfmt_float_done
    cmp w2, #'E'
    b.eq .Lfmt_float_done
    cmp w2, #'n'
    b.eq .Lfmt_float_done
    cmp w2, #'i'
    b.eq .Lfmt_float_done
    add w1, w1, #1
    b .Lfmt_float_scan
.Lfmt_float_append:
    // No marker found: append ".0" and a NUL terminator.
    add x3, x19, w0, sxtw
    mov w2, #'.'
    strb w2, [x3]
    mov w2, #'0'
    strb w2, [x3, #1]
    strb wzr, [x3, #2]
.Lfmt_float_done:
    ldp x19, x30, [sp], #16
    ret

___nexa_print_float:
    // d0 = the double. Format it into a stack buffer, then print it
    // with a newline.
    stp x29, x30, [sp, #-16]!
    mov x29, sp
    sub sp, sp, #48
    mov x0, sp
    bl ___nexa_format_float
    mov x0, sp
    bl _puts
    add sp, sp, #48
    ldp x29, x30, [sp], #16
    ret

___nexa_print_string:
    b _puts

___nexa_print_bool:
    cbz x0, .Lprint_false
    adrp x0, .LC_bool_true@PAGE
    add x0, x0, .LC_bool_true@PAGEOFF
    b _puts
.Lprint_false:
    adrp x0, .LC_bool_false@PAGE
    add x0, x0, .LC_bool_false@PAGEOFF
    b _puts

.section __TEXT,__const
.Lerr_div_zero:
    .asciz "integer divide by zero\n"
.Lerr_div_overflow:
    .asciz "integer division overflow\n"
.Lerr_assert:
    .asciz "assertion failed\n"
.Lerr_int_overflow:
    .asciz "integer overflow\n"
.Lerr_str_size:
    .asciz "string concatenation overflow\n"
.Lerr_arr_size:
    .asciz "array append overflow\n"
.Lerr_oom:
    .asciz "out of memory\n"
.Lerr_index:
    .asciz "index out of bounds\n"
.Lerr_stack_overflow:
    .asciz "stack overflow (recursion too deep)\n"
.section __TEXT,__text
"#
}
