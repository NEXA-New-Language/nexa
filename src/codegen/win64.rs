use crate::semantics::{reachable_types, AnalyzedProgram, SemanticAnalyzer};
use crate::syntax::ast::*;
use crate::types::Type;
use std::collections::{HashMap, HashSet};

/// Native Windows x86-64 backend. Programs are lowered directly to GNU as
/// Intel-syntax assembly and linked with the MinGW C runtime into a PE32+
/// executable; there is no interpreter or bytecode VM in the
/// compilation/execution path.
///
/// The only difference from the Linux x86-64 backend is the calling
/// convention: integer arguments in rcx/rdx/r8/r9 (four only), float
/// arguments in xmm0-xmm3 (four only), a 32-byte caller-allocated shadow
/// space below the return address, and xmm6-xmm9 callee-saved (so float
/// registers need no spilling around calls, but must be saved/restored
/// by any function that uses them).
pub struct Win64CodeGen {
    label_id: usize,
    string_literals: Vec<(String, String)>,
    float_literals: Vec<(String, u64)>,
    /// Runtime-error location prefixes (`file:line:col: `), interned.
    loc_literals: Vec<(String, String)>,
}

impl Default for Win64CodeGen {
    fn default() -> Self {
        Self::new()
    }
}

impl Win64CodeGen {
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
        // Windows passes only four arguments in registers, so the fifth
        // and later go on the stack; the frame also reserves the 32-byte
        // (4-word) caller-allocated shadow space at [rsp], so every call
        // from the function body has its home space ready.
        let outgoing = max_stack_args.saturating_sub(4);
        let words = analyzed.slot_types.len() + max_depth + outgoing + 4;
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

        let main_saved = GenCtx::padded_callee_saved(&main_int_regs);
        let mut main_code = String::new();
        main_code.push_str(".globl main\nmain:\n");
        // Push the callee-saved registers main uses before `push rbp`,
        // then the float registers it uses (callee-saved on Windows).
        for reg in &main_saved {
            main_code.push_str(&format!("    push {}\n", reg));
        }
        let main_saved_float = GenCtx::push_float_regs(&main_float_regs, &mut main_code);
        main_code.push_str("    push rbp\n    mov rbp, rsp\n");
        main_code.push_str(&format!("    sub rsp, {}\n", ctx.frame_size));
        ctx.zero_heap_frame_slots(&main_slots, &mut main_code);
        ctx.zero_heap_regs(&main_slots, &mut main_code);
        // argc/argv are still in the argument registers here;
        // hand them to the runtime before any other call.
        main_code.push_str("    call __nexa_init_args\n");
        main_code.push_str("    call __nexa_init_stack_limit\n");
        main_code.push_str(&main_body);
        // Free the strings main owns (its top-level string locals).
        let main_owned_slots = ctx.owned_slots_in_stmts(&analyzed.program.statements);
        ctx.release_owned_slots(&main_owned_slots, &mut main_code);
        main_code.push_str("    xor eax, eax\n    leave\n");
        GenCtx::pop_float_regs(main_saved_float, &main_float_regs, &mut main_code);
        GenCtx::pop_callee_saved(&main_saved, &mut main_code);
        main_code.push_str("    ret\n");

        let mut rodata = String::from(".section .rodata\n");
        rodata.push_str(".LC_fmt_int:\n    .asciz \"%ld\\n\"\n");
        rodata.push_str(".LC_fmt_float:\n    .asciz \"%.17g\\n\"\n");
        rodata.push_str(".LC_fmt_float_plain:\n    .asciz \"%.17g\"\n");
        rodata.push_str(".LC_fmt_int_plain:\n    .asciz \"%ld\"\n");
        rodata.push_str(".LC_fmt_str:\n    .asciz \"%s\"\n");
        rodata.push_str(".LC_struct_null:\n    .asciz \"null\"\n");
        rodata.push_str(".LC_bool_true:\n    .asciz \"true\"\n");
        rodata.push_str(".LC_bool_false:\n    .asciz \"false\"\n");
        rodata.push_str(".LC_sign_mask:\n    .quad 0x8000000000000000, 0\n");
        for (label, bits) in &self.float_literals {
            rodata.push_str(&format!("{}:\n    .quad {}\n", label, bits));
        }
        for (label, content) in &self.loc_literals {
            rodata.push_str(&format!("{}:\n", label));
            emit_bytes(&mut rodata, content.as_bytes());
            rodata.push_str("    .byte 0\n");
        }
        // String literals live in writable .data: their headers carry a
        // reference count (0 = immortal, never freed), and .rodata is
        // read-only.
        let mut data = String::from(".section .data\n");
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
            ".section .bss\n    .balign 8\n    .globl __nexa_ui_state\n__nexa_ui_state:\n    .zero {}\n",
            state_bytes
        );

        format!(
            ".intel_syntax noprefix\n{}\n{}\n.text\n{}{}{}{}\n",
            rodata,
            data,
            runtime_asm(),
            functions_code,
            main_code,
            bss
        )
    }

    /// UI 1.0 backend (spec section 8): state lives in a global array
    /// shared by `main`, the render function and every event handler;
    /// `main` hands the render function to the native UI runtime
    /// (`nexa_ui_init` / `nexa_ui_run`, see src/ui/runtime.c), which owns
    /// the window, the event loop and re-rendering after each event.
    ///
    /// Windows calling convention: integer/pointer arguments in
    /// rcx/rdx/r8/r9, float arguments in xmm0-xmm3 by argument position,
    /// a 32-byte caller-allocated shadow space below the return address,
    /// and a 16-byte aligned stack at every call. The frame reserves the
    /// 4 shadow words like the non-UI path, so every call from `main`,
    /// the render function and the handlers has its home space ready.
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
        // Windows passes only four arguments in registers, so the fifth
        // and later go on the stack; the frame also reserves the 32-byte
        // (4-word) caller-allocated shadow space at [rsp], so every call
        // from the function body has its home space ready.
        let outgoing = max_stack_args.saturating_sub(4);
        let words = analyzed.slot_types.len() + max_depth + outgoing + 4;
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
        // nexa_ui_init(render, app_name): the render function pointer
        // goes in rcx, the app name in rdx.
        main_body.push_str("    lea rcx, [rip + __nexa_ui_render]\n");
        main_body.push_str(&format!("    lea rdx, [rip + {}]\n", app_name_label));
        main_body.push_str("    call nexa_ui_init\n");
        main_body.push_str("    call nexa_ui_run\n");

        let main_saved = GenCtx::padded_callee_saved(&main_int_regs);
        let mut main_code = String::new();
        main_code.push_str(".globl main\nmain:\n");
        // Push the callee-saved registers main uses before `push rbp`,
        // then the float registers it uses (callee-saved on Windows).
        for reg in &main_saved {
            main_code.push_str(&format!("    push {}\n", reg));
        }
        let main_saved_float = GenCtx::push_float_regs(&main_float_regs, &mut main_code);
        main_code.push_str("    push rbp\n    mov rbp, rsp\n");
        main_code.push_str(&format!("    sub rsp, {}\n", ctx.frame_size));
        ctx.zero_heap_frame_slots(&main_slots, &mut main_code);
        ctx.zero_heap_regs(&main_slots, &mut main_code);
        // argc/argv are still in the argument registers here;
        // hand them to the runtime before any other call.
        main_code.push_str("    call __nexa_init_args\n");
        main_code.push_str("    call __nexa_init_stack_limit\n");
        main_code.push_str(&main_body);
        main_code.push_str("    xor eax, eax\n    leave\n");
        GenCtx::pop_float_regs(main_saved_float, &main_float_regs, &mut main_code);
        GenCtx::pop_callee_saved(&main_saved, &mut main_code);
        main_code.push_str("    ret\n");

        let mut rodata = String::from(".section .rodata\n");
        rodata.push_str(".LC_fmt_int:\n    .asciz \"%ld\\n\"\n");
        rodata.push_str(".LC_fmt_float:\n    .asciz \"%.17g\\n\"\n");
        rodata.push_str(".LC_fmt_float_plain:\n    .asciz \"%.17g\"\n");
        rodata.push_str(".LC_fmt_int_plain:\n    .asciz \"%ld\"\n");
        rodata.push_str(".LC_fmt_str:\n    .asciz \"%s\"\n");
        rodata.push_str(".LC_struct_null:\n    .asciz \"null\"\n");
        rodata.push_str(".LC_bool_true:\n    .asciz \"true\"\n");
        rodata.push_str(".LC_bool_false:\n    .asciz \"false\"\n");
        rodata.push_str(".LC_sign_mask:\n    .quad 0x8000000000000000, 0\n");
        for (label, bits) in &self.float_literals {
            rodata.push_str(&format!("{}:\n    .quad {}\n", label, bits));
        }
        for (label, content) in &self.loc_literals {
            rodata.push_str(&format!("{}:\n", label));
            emit_bytes(&mut rodata, content.as_bytes());
            rodata.push_str("    .byte 0\n");
        }
        // String literals live in writable .data: their headers carry a
        // reference count (0 = immortal, never freed), and .rodata is
        // read-only.
        let mut data = String::from(".section .data\n");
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

        let state_bytes = analyzed.slot_types.len().max(1) * 8;
        let bss = format!(
            ".section .bss\n    .balign 8\n    .globl __nexa_ui_state\n__nexa_ui_state:\n    .zero {}\n",
            state_bytes
        );

        format!(
            ".intel_syntax noprefix\n{}\n{}\n.text\n{}{}{}{}\n{}\n",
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

/// Register allocation: which stack slots live in a register instead of
/// the frame. Integer/pointer values (Int, Bool, Struct, Array) use the
/// callee-saved registers r12-r15; Float values use xmm6-xmm9 (xmm0 is
/// the expression result, xmm1 the binary-operation scratch, and
/// xmm0-xmm5 are the float argument registers, so a variable register
/// must not overlap them). String
/// slots stay on the stack (their address is taken by
/// `__nexa_str_append`), and UI state slots stay in the global state
/// array. Allocation is global, in slot-index order, so the first few
/// variables of each class get a register and the rest spill to the stack.
struct RegAlloc {
    /// slot -> register name ("r12".."r15" or "xmm2".."xmm5").
    map: HashMap<usize, &'static str>,
}

impl RegAlloc {
    fn new(analyzed: &AnalyzedProgram) -> Self {
        const INT_REGS: [&str; 4] = ["r12", "r13", "r14", "r15"];
        const FLOAT_REGS: [&str; 4] = ["xmm6", "xmm7", "xmm8", "xmm9"];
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
    /// They are spilled to their home slots around calls. Set at
    /// function entry.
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
    /// keeps the plain label (`__nexa_action_log`); with several overloads
    /// each gets a numeric suffix (`__nexa_action_log_0`, `_1`, ...).
    fn action_label(name: &str, overload_count: usize, overload: usize) -> String {
        if overload_count <= 1 {
            format!("__nexa_action_{}", name)
        } else {
            format!("__nexa_action_{}_{}", name, overload)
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

    /// Emit a call to `__nexa_runtime_error(message, location)` for the
    /// trap at `span`. The helper aligns its own stack (and allocates
    /// its shadow space) and never returns, so no adjustment is needed
    /// here.
    fn emit_runtime_error(&mut self, out: &mut String, err: &str, span: Span) {
        let loc = self.err_loc_label(span);
        out.push_str(&format!(
            "    lea rcx, [rip + {err}]\n    lea rdx, [rip + {loc}]\n    call __nexa_runtime_error\n"
        ));
    }

    /// After an integer add/sub/mul/neg: trap on overflow with the
    /// location of `span`. The not-overflow branch is the hot path; the
    /// trap sequence falls through and never returns.
    fn emit_overflow_trap(&mut self, out: &mut String, span: Span) {
        let ok = self.label("ovf_ok");
        out.push_str(&format!("    jno {ok}\n"));
        self.emit_runtime_error(out, ".Lerr_int_overflow", span);
        out.push_str(&format!("{ok}:\n"));
    }

    /// Load the trap location for `span` into r8, the third argument
    /// register of the runtime helpers that can trap (`__nexa_div`,
    /// `__nexa_concat`, `__nexa_append_array_*`, ...).
    fn load_err_loc(&mut self, out: &mut String, span: Span) {
        let loc = self.err_loc_label(span);
        out.push_str(&format!("    lea r8, [rip + {loc}]\n"));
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
        out.push_str(&format!("    lea rax, [rsp - {}]\n", needed));
        out.push_str("    cmp rax, [rip + __nexa_stack_limit]\n");
        out.push_str(&format!("    jae {}\n", ok));
        // The location is the action's declaration: the guard runs in
        // the callee, so the call site is not known here. The error
        // helper aligns its own stack, so no shadow space is needed
        // before this call even though the frame is not set up yet.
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
        // Windows passes only four integer arguments (rcx, rdx, r8, r9)
        // and four float arguments (xmm0-xmm3); the rest go on the stack.
        // xmm6-xmm9 are callee-saved on Windows, so the float registers
        // this function uses are saved here (like the integer ones) and
        // restored in the epilogue.
        self.emit_stack_check(
            Self::padded_callee_saved(&int_regs_used).len()
                + float_regs_used.len().div_ceil(2) * 2,
            name.span,
            out,
        );
        let saved = Self::push_callee_saved(&int_regs_used, out);
        let saved_float = Self::push_float_regs(&float_regs_used, out);
        let saved_total = saved.len() + saved_float;
        out.push_str("    push rbp\n    mov rbp, rsp\n");
        out.push_str(&format!("    sub rsp, {}\n", self.frame_size));
        self.zero_heap_frame_slots(&slots, out);
        self.zero_heap_regs(&slots, out);
        let int_regs = ["rcx", "rdx", "r8", "r9"];
        let float_regs = ["xmm0", "xmm1", "xmm2", "xmm3"];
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
                    if float_i < 4 {
                        let arg = float_regs[float_i];
                        if let Some(reg) = self.slot_reg(slot) {
                            out.push_str(&format!("    movsd {}, {}\n", reg, arg));
                        } else {
                            out.push_str(&format!(
                                "    movsd [rbp - {}], {}\n",
                                off, arg
                            ));
                        }
                        float_i += 1;
                    } else {
                        // Stack argument i lives at [rbp + 48 + 8*N + 8*i]:
                        // 16 for the saved rbp and return address, 32 for
                        // the caller's shadow space, and N 8-byte slots for
                        // the callee-saved registers pushed before
                        // `push rbp` (integer and float).
                        let arg_off = 48 + saved_total * 8 + stack_i * 8;
                        out.push_str(&format!("    mov rax, [rbp + {}]\n", arg_off));
                        if let Some(reg) = self.slot_reg(slot) {
                            out.push_str(&format!("    movq {}, rax\n", reg));
                        } else {
                            out.push_str(&format!("    mov [rbp - {}], rax\n", off));
                        }
                        stack_i += 1;
                    }
                }
                _ => {
                    if int_i < 4 {
                        let arg = int_regs[int_i];
                        if let Some(reg) = self.slot_reg(slot) {
                            out.push_str(&format!("    mov {}, {}\n", reg, arg));
                        } else {
                            out.push_str(&format!("    mov [rbp - {}], {}\n", off, arg));
                        }
                        int_i += 1;
                    } else {
                        let arg_off = 48 + saved_total * 8 + stack_i * 8;
                        out.push_str(&format!("    mov rax, [rbp + {}]\n", arg_off));
                        if let Some(reg) = self.slot_reg(slot) {
                            out.push_str(&format!("    mov {}, rax\n", reg));
                        } else {
                            out.push_str(&format!("    mov [rbp - {}], rax\n", off));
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
        // The return label: a `return` jumps here with the value in rax
        // (or xmm0 for Float). Preserve it across the release below, whose
        // helper calls clobber rax. The value is saved above the 32-byte
        // shadow space (push 8 + sub 40 = 48 bytes, so the stack stays
        // aligned), where the release helpers' shadow-space use cannot
        // overwrite it. A returned heap value borrowed from a slot was
        // retained by the `return` statement, so the slot's release leaves
        // the caller's reference alive. Falling off the end is unreachable
        // for actions with a return type (semantic analysis requires every
        // path to return), and void callers ignore rax.
        out.push_str(&format!("{}:\n", ret_label));
        out.push_str("    push rax\n    sub rsp, 40\n    movsd [rsp + 32], xmm0\n");
        // Free the heap values this action owns: its string/struct
        // parameters and its string/struct locals. The caller keeps its
        // own references (a heap argument copied from a variable or a
        // field was retained at the call site).
        owned_slots.extend(self.owned_slots_in_stmts(&body.statements));
        self.release_owned_slots(&owned_slots, out);
        out.push_str("    movsd xmm0, [rsp + 32]\n    add rsp, 40\n    pop rax\n");
        out.push_str("    leave\n");
        Self::pop_float_regs(saved_float, &float_regs_used, out);
        Self::pop_callee_saved(&saved, out);
        out.push_str("    ret\n");
        self.return_label = None;
        self.current_int_regs = Vec::new();
        self.current_float_regs = Vec::new();
    }

    // --------------------------------------------------------------
    // NEXA UI 1.0 code generation (spec section 8).
    // --------------------------------------------------------------

    fn gen_ui_handler(&mut self, info: &UiHandlerInfo, index: usize, out: &mut String) {
        out.push_str(&format!("__nexa_ui_handler_{}:\n", index));
        // Registers this handler's slots use (parameter included).
        let mut slots = self.slots_in_stmts(&info.body.statements);
        if let Some((param, _)) = &info.param {
            slots.insert(self.binding(param.span));
        }
        let (int_regs_used, float_regs_used) = self.regs_for_slots(&slots);
        self.current_int_regs = int_regs_used.clone();
        self.current_float_regs = float_regs_used.clone();
        // Like gen_action: the integer and float callee-saved registers
        // this handler uses are saved before `push rbp`, each list
        // padded to an even count so the stack stays 16-byte aligned.
        let saved = Self::push_callee_saved(&int_regs_used, out);
        let saved_float = Self::push_float_regs(&float_regs_used, out);
        out.push_str("    push rbp\n    mov rbp, rsp\n");
        out.push_str(&format!("    sub rsp, {}\n", self.frame_size));
        self.zero_heap_frame_slots(&slots, out);
        self.zero_heap_regs(&slots, out);
        let mut owned_slots = Vec::new();
        if let Some((param, ty)) = &info.param {
            // The runtime passes the event value in rcx (string pointer
            // or 0/1 for a checkbox).
            let slot = self.binding(param.span);
            if ty.is_heap() {
                owned_slots.push(slot);
            }
            if let Some(reg) = self.slot_reg(slot) {
                if *ty == Type::Float {
                    out.push_str(&format!("    movq {}, rcx\n", reg));
                } else {
                    out.push_str(&format!("    mov {}, rcx\n", reg));
                }
            } else {
                let off = self.offset(slot);
                out.push_str(&format!("    mov [rbp - {}], rcx\n", off));
            }
        }
        let ret_label = format!("__nexa_ui_handler_{}_ret", index);
        self.return_label = Some(ret_label.clone());
        for stmt in &info.body.statements {
            self.gen_stmt(stmt, 0, out);
        }
        // A bare `return` in a handler jumps here. Free the heap values
        // this handler owns: its string/struct parameter (a value handed
        // in from the UI) and its string/struct locals. State slots
        // persist across handlers and are never released here. Handlers
        // never return a value, and the caller ignores rax.
        out.push_str(&format!("{}:\n", ret_label));
        owned_slots.extend(self.owned_slots_in_stmts(&info.body.statements));
        self.release_owned_slots(&owned_slots, out);
        out.push_str("    leave\n");
        Self::pop_float_regs(saved_float, &float_regs_used, out);
        Self::pop_callee_saved(&saved, out);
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
    /// element in rcx and its index in rdx. Both are stored into the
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
        out.push_str(&format!("__nexa_ui_foreach_body_{}:\n", index));
        // Registers this template's slots use (item and index included).
        let mut slots = self.slots_in_ui_items(info.template);
        slots.insert(self.binding(info.item.span));
        slots.insert(self.binding(info.index.span));
        let (int_regs_used, float_regs_used) = self.regs_for_slots(&slots);
        self.current_int_regs = int_regs_used.clone();
        self.current_float_regs = float_regs_used.clone();
        // Like gen_ui_handler: the integer and float callee-saved
        // registers this template uses are saved before `push rbp`, each
        // list padded to an even count so the stack stays 16-byte aligned.
        let saved = Self::push_callee_saved(&int_regs_used, out);
        let saved_float = Self::push_float_regs(&float_regs_used, out);
        out.push_str("    push rbp\n    mov rbp, rsp\n");
        out.push_str(&format!("    sub rsp, {}\n", self.frame_size));
        self.zero_heap_frame_slots(&slots, out);
        self.zero_heap_regs(&slots, out);
        let elem_ty = match self.expr_type(info.items) {
            Type::Array(elem) => *elem,
            _ => unreachable!("ForEach items checked to be an array by semantics"),
        };
        for (param, arg, ty) in [
            (info.item, "rcx", elem_ty),
            (info.index, "rdx", Type::Int),
        ] {
            let slot = self.binding(param.span);
            if self.is_state_slot(slot) {
                out.push_str(&format!(
                    "    mov [rip + __nexa_ui_state + {}], {}\n",
                    slot * 8,
                    arg
                ));
            } else if let Some(reg) = self.slot_reg(slot) {
                if ty == Type::Float {
                    out.push_str(&format!("    movq {}, {}\n", reg, arg));
                } else {
                    out.push_str(&format!("    mov {}, {}\n", reg, arg));
                }
            } else {
                let off = self.offset(slot);
                out.push_str(&format!("    mov [rbp - {}], {}\n", off, arg));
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
        out.push_str("    leave\n");
        Self::pop_float_regs(saved_float, &float_regs_used, out);
        Self::pop_callee_saved(&saved, out);
        out.push_str("    ret\n");
        self.current_int_regs = Vec::new();
        self.current_float_regs = Vec::new();
    }

    /// The render function: prints the snapshot (headless backend) and
    /// creates/updates the native widgets (windowed backend) in one pass.
    /// Called by the C runtime, so the prologue is just `push rbp` and
    /// the frame: at entry rsp is 8 mod 16 (return address), after the
    /// push it is aligned, and the frame size is a multiple of 16, so
    /// every runtime call below is aligned and has its shadow space in
    /// the frame.
    fn gen_ui_render(
        &mut self,
        app: &UiApp,
        handler_indices: &HashMap<Span, usize>,
        foreach_indices: &HashMap<Span, usize>,
        foreach_ctx: Option<(usize, usize)>,
        out: &mut String,
    ) {
        out.push_str("__nexa_ui_render:\n");
        out.push_str("    push rbp\n    mov rbp, rsp\n");
        out.push_str(&format!("    sub rsp, {}\n", self.frame_size));
        out.push_str("    call nexa_ui_begin_render\n");
        if let Some(window) = &app.window {
            self.gen_ui_window(app, window, handler_indices, foreach_indices, foreach_ctx, out);
        }
        out.push_str("    xor eax, eax\n    leave\n    ret\n");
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
                out.push_str("    mov rcx, 800\n    call nexa_ui_print_int\n");
                self.print_static("x", out);
                out.push_str("    mov rcx, 600\n    call nexa_ui_print_int\n");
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
        out.push_str("    call nexa_ui_print_nl\n");

        match title_prop {
            Some(prop) => {
                self.eval_to_temp(&prop.args[0], 0, out);
            }
            None => {
                let label = self.intern_string(&app.name);
                let temp = self.temp_offset(0);
                out.push_str(&format!("    lea rax, [rip + {}]\n", label));
                out.push_str(&format!("    mov [rbp - {}], rax\n", temp));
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
                    out.push_str(&format!(
                        "    mov rax, {}\n    mov [rbp - {}], rax\n",
                        value, temp
                    ));
                }
            }
        }
        // nexa_ui_window(title, w, h): all three in rcx/rdx/r8.
        out.push_str(&format!(
            "    mov rcx, [rbp - {}]\n",
            self.temp_offset(0)
        ));
        out.push_str(&format!(
            "    mov rdx, [rbp - {}]\n",
            self.temp_offset(1)
        ));
        out.push_str(&format!(
            "    mov r8, [rbp - {}]\n",
            self.temp_offset(2)
        ));
        out.push_str("    call nexa_ui_window\n");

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
        out.push_str(&format!("    lea rcx, [rip + {}]\n", name_label));
        let temp = self.temp_offset(0);
        match ty {
            Type::Float => {
                // The value is the second argument, so it goes in xmm1.
                out.push_str(&format!("    movsd xmm1, [rbp - {}]\n", temp));
                out.push_str("    call nexa_ui_prop_float\n");
            }
            Type::String => {
                out.push_str(&format!("    mov rdx, [rbp - {}]\n", temp));
                out.push_str("    call nexa_ui_prop_str\n");
            }
            Type::Bool => {
                out.push_str(&format!("    mov rdx, [rbp - {}]\n", temp));
                out.push_str("    call nexa_ui_prop_bool\n");
            }
            _ => {
                out.push_str(&format!("    mov rdx, [rbp - {}]\n", temp));
                out.push_str("    call nexa_ui_prop_int\n");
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
                out.push_str("    call nexa_ui_print_nl\n");
                out.push_str(&format!(
                    "    mov ecx, {}\n    call nexa_ui_begin_layout\n",
                    kind_id
                ));
                for item in items {
                    if let UiItem::Property(prop) = item {
                        self.gen_ui_prop_call(prop, out);
                    }
                }
                self.gen_ui_items(items, depth + 1, handler_indices, foreach_indices, foreach_ctx, out);
                out.push_str("    call nexa_ui_end_layout\n");
            }
            UiComponent::Text { value, props, .. } => {
                self.print_indent(depth, out);
                self.print_static("Text ", out);
                self.print_expr_value(value, out);
                self.print_ui_props(props, out);
                out.push_str("    call nexa_ui_print_nl\n");
                match self.expr_type(value) {
                    Type::Float => {
                        self.gen_expr(value, 0, out);
                        out.push_str("    call nexa_ui_text_float\n");
                    }
                    Type::String => {
                        self.gen_expr(value, 0, out);
                        if self.owned_heap_type(value).is_some() {
                            // A concatenation (or a value loaded out of a
                            // fresh container) rendered directly is a
                            // temporary: the runtime copies it, then it is
                            // released (every render would otherwise leak
                            // one string). The pointer is stashed in the
                            // frame temp (free once gen_expr returns) so
                            // no push is needed and the stack stays
                            // aligned across both calls.
                            let temp = self.temp_offset(0);
                            out.push_str(&format!(
                                "    mov [rbp - {}], rax\n    mov rcx, rax\n    call nexa_ui_text_str\n    mov rcx, [rbp - {}]\n    call __nexa_release\n",
                                temp, temp
                            ));
                        } else {
                            out.push_str("    mov rcx, rax\n    call nexa_ui_text_str\n");
                        }
                    }
                    Type::Bool => {
                        self.gen_expr(value, 0, out);
                        out.push_str("    mov rcx, rax\n    call nexa_ui_text_bool\n");
                    }
                    Type::Enum(_, _) => {
                        // Render `Shape.Circle(2.0)` as text through
                        // the piecewise buffer (the default arm would
                        // print the pointer as int). An owned
                        // temporary is released after rendering.
                        let enum_ty = self.expr_type(value);
                        self.gen_expr(value, 0, out);
                        out.push_str("    push rax\n    push rax\n");
                        out.push_str("    call nexa_ui_text_begin\n");
                        out.push_str("    mov rax, [rsp]\n");
                        self.text_ui_enum_value(&enum_ty, out);
                        out.push_str("    call nexa_ui_text_end\n");
                        out.push_str("    pop rax\n    pop rax\n");
                        if self.owned_heap_type(value).is_some() {
                            out.push_str("    mov rcx, rax\n");
                            self.emit_release_rcx(&enum_ty, out);
                        }
                    }
                    _ => {
                        self.gen_expr(value, 0, out);
                        out.push_str("    mov rcx, rax\n    call nexa_ui_text_int\n");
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
                out.push_str("    call nexa_ui_print_nl\n");
                let label_owns = self.owned_heap_type(label).is_some();
                self.gen_expr(label, 0, out);
                // nexa_ui_button(label, handler): rcx, rdx. An owned
                // label is stashed in the frame temp across the call
                // (see the Text case) and released afterwards.
                let temp = self.temp_offset(0);
                if label_owns {
                    out.push_str(&format!("    mov [rbp - {}], rax\n", temp));
                }
                out.push_str("    mov rcx, rax\n");
                let span = handler.as_ref().map(|h| h.span);
                self.emit_handler_ptr(handler_indices, span, "rdx", out);
                // nexa_ui_button_ctx(label, handler, item_slot,
                // index_slot): the extra slots go in r8/r9. Inside a
                // ForEach template the runtime captures this row's
                // item/index (the slots hold the current element while
                // the template runs) and restores them before the
                // handler runs, so the handler acts on its own row.
                match foreach_ctx {
                    Some((item_slot, index_slot)) => {
                        out.push_str(&format!(
                            "    mov r8, {}\n    mov r9, {}\n    call nexa_ui_button_ctx\n",
                            item_slot, index_slot
                        ));
                    }
                    None => {
                        out.push_str("    call nexa_ui_button\n");
                    }
                }
                if label_owns {
                    out.push_str(&format!(
                        "    mov rcx, [rbp - {}]\n    call __nexa_release\n",
                        temp
                    ));
                }
                for prop in props {
                    self.gen_ui_prop_call(prop, out);
                }
            }
            UiComponent::TextField { bound, handler, .. } => {
                self.print_indent(depth, out);
                self.print_static("TextField ", out);
                self.print_expr_value(bound, out);
                out.push_str("    call nexa_ui_print_nl\n");
                let key = match bound {
                    Expr::Variable { name } => name.name.clone(),
                    _ => String::new(),
                };
                let key_label = self.intern_string(&key);
                self.eval_to_temp(bound, 0, out);
                out.push_str(&format!("    lea rcx, [rip + {}]\n", key_label));
                out.push_str(&format!(
                    "    mov rdx, [rbp - {}]\n",
                    self.temp_offset(0)
                ));
                let span = handler.as_ref().map(|h| h.span);
                self.emit_handler_ptr(handler_indices, span, "r8", out);
                // nexa_ui_textfield_ctx(key, value, handler, item_slot,
                // index_slot): the first four go in rcx/rdx/r8/r9 and
                // the fifth on the stack at [rsp + 32] (32-byte shadow
                // space plus the 16-byte aligned sub rsp, 48), restored
                // after the call. Inside a ForEach template the runtime
                // captures this row's item/index (see the Button arm).
                match foreach_ctx {
                    Some((item_slot, index_slot)) => {
                        out.push_str(&format!(
                            "    mov r9, {}\n    mov rax, {}\n    sub rsp, 48\n    mov [rsp + 32], rax\n    call nexa_ui_textfield_ctx\n    add rsp, 48\n",
                            item_slot, index_slot
                        ));
                    }
                    None => {
                        out.push_str("    call nexa_ui_textfield\n");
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
                out.push_str("    call nexa_ui_print_nl\n");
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
                // state_slot): rcx/rdx/r8/r9 plus the state slot on
                // the stack at [rsp + 32] (see the TextField arm). An
                // owned label temporary is stashed in the frame temp
                // across the call and released afterwards (the
                // runtime copies what it displays).
                let label_owns = label
                    .as_ref()
                    .map(|l| self.owned_heap_type(l).is_some())
                    .unwrap_or(false);
                if let Some(label) = label {
                    self.eval_to_temp(label, 0, out);
                    self.gen_expr(bound, 0, out);
                    out.push_str("    mov r8, rax\n");
                    out.push_str(&format!(
                        "    mov rdx, [rbp - {}]\n",
                        self.temp_offset(0)
                    ));
                } else {
                    self.eval_to_temp(bound, 0, out);
                    out.push_str(&format!(
                        "    mov r8, [rbp - {}]\n",
                        self.temp_offset(0)
                    ));
                    out.push_str(&format!("    lea rdx, [rip + {}]\n", key_label));
                }
                out.push_str(&format!("    lea rcx, [rip + {}]\n", key_label));
                let span = handler.as_ref().map(|h| h.span);
                self.emit_handler_ptr(handler_indices, span, "r9", out);
                // nexa_ui_checkbox_ctx(key, label, checked, handler,
                // state_slot, item_slot, index_slot): the stack
                // arguments sit at [rsp + 32]/[rsp + 40]/[rsp + 48],
                // so the adjustment grows to 64 to stay 16-byte
                // aligned. Inside a ForEach template the runtime
                // captures this row's item/index (see the Button arm).
                match foreach_ctx {
                    Some((item_slot, index_slot)) => {
                        out.push_str(&format!(
                            "    mov rax, {}\n    sub rsp, 64\n    mov [rsp + 32], rax\n    mov rax, {}\n    mov [rsp + 40], rax\n    mov rax, {}\n    mov [rsp + 48], rax\n    call nexa_ui_checkbox_ctx\n    add rsp, 64\n",
                            slot, item_slot, index_slot
                        ));
                    }
                    None => {
                        out.push_str(&format!(
                            "    mov rax, {}\n    sub rsp, 48\n    mov [rsp + 32], rax\n    call nexa_ui_checkbox\n    add rsp, 48\n",
                            slot
                        ));
                    }
                }
                if label_owns {
                    out.push_str(&format!(
                        "    mov rcx, [rbp - {}]\n    call __nexa_release\n",
                        self.temp_offset(0)
                    ));
                }
            }
            UiComponent::Spacer { .. } => {
                self.print_indent(depth, out);
                self.print_static("Spacer", out);
                out.push_str("    call nexa_ui_print_nl\n");
                out.push_str("    call nexa_ui_spacer\n");
            }
            UiComponent::Divider { .. } => {
                self.print_indent(depth, out);
                self.print_static("Divider", out);
                out.push_str("    call nexa_ui_print_nl\n");
                out.push_str("    call nexa_ui_divider\n");
            }
            UiComponent::Image { source, .. } => {
                self.print_indent(depth, out);
                self.print_static("Image ", out);
                self.print_expr_value(source, out);
                out.push_str("    call nexa_ui_print_nl\n");
                self.gen_expr(source, 0, out);
                out.push_str("    mov rcx, rax\n    call nexa_ui_image\n");
            }
            UiComponent::ForEach { items, span, .. } => {
                let index = foreach_indices
                    .get(span)
                    .copied()
                    .expect("foreach body collected");
                self.print_indent(depth, out);
                self.print_static("ForEach", out);
                out.push_str("    call nexa_ui_print_nl\n");
                // Evaluate the array into a temp (no push: the stack
                // must stay 16-byte aligned across the runtime call).
                // rcx is the array data pointer; its length lives in the
                // header at -24. The runtime calls the template function
                // once per element.
                let items_ty = self.expr_type(items);
                let items_owns = self.owned_heap_type(items).is_some();
                self.eval_to_temp(items, 0, out);
                let temp = self.temp_offset(0);
                out.push_str(&format!("    mov rcx, [rbp - {}]\n", temp));
                out.push_str("    mov rdx, [rcx - 24]\n");
                out.push_str(&format!(
                    "    lea r8, [rip + __nexa_ui_foreach_body_{}]\n",
                    index
                ));
                out.push_str("    call nexa_ui_foreach\n");
                if items_owns {
                    out.push_str(&format!("    mov rcx, [rbp - {}]\n", temp));
                    self.emit_release_rcx(&items_ty, out);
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
                out.push_str("    call nexa_ui_print_nl\n");
                out.push_str("    call nexa_ui_begin_dynamic\n");
                self.gen_expr(cond, 0, out);
                let else_label = self.label("ui_if_else");
                let end_label = self.label("ui_if_end");
                out.push_str("    test rax, rax\n");
                out.push_str(&format!("    jz {}\n", else_label));
                self.gen_ui_items(
                    then_items,
                    depth + 1,
                    handler_indices,
                    foreach_indices,
                    foreach_ctx,
                    out,
                );
                out.push_str(&format!("    jmp {}\n", end_label));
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
                out.push_str("    call nexa_ui_end_dynamic\n");
            }
            UiComponent::Tabs { bound, labels, .. } => {
                self.print_indent(depth, out);
                self.print_static("Tabs selected=", out);
                self.print_expr_value(bound, out);
                out.push_str("    call nexa_ui_print_nl\n");
                let slot = match bound {
                    Expr::Variable { name } => self.binding(name.span),
                    _ => 0,
                };
                let labels_ty = self.expr_type(labels);
                let labels_owns = self.owned_heap_type(labels).is_some();
                self.eval_to_temp(labels, 0, out);
                self.eval_to_temp(bound, 1, out);
                // nexa_ui_tabs(labels, len, state_slot, current):
                // rcx, rdx, r8, r9. The labels array length lives in
                // the header at -24 (see the ForEach arm).
                out.push_str(&format!(
                    "    mov rcx, [rbp - {}]\n",
                    self.temp_offset(0)
                ));
                out.push_str("    mov rdx, [rcx - 24]\n");
                out.push_str(&format!("    mov r8, {}\n", slot));
                out.push_str(&format!(
                    "    mov r9, [rbp - {}]\n",
                    self.temp_offset(1)
                ));
                out.push_str("    call nexa_ui_tabs\n");
                if labels_owns {
                    out.push_str(&format!(
                        "    mov rcx, [rbp - {}]\n",
                        self.temp_offset(0)
                    ));
                    self.emit_release_rcx(&labels_ty, out);
                }
            }
        }
    }

    fn is_state_slot(&self, slot: usize) -> bool {
        self.analyzed.state_slots.contains(&slot)
    }

    /// Store rax/xmm0 into a binding: a register-allocated slot takes
    /// a register move, `state` variables live in the global
    /// `__nexa_ui_state` array, ordinary locals live in the stack frame.
    fn store_slot(&self, out: &mut String, ty: &Type, slot: usize) {
        if let Some(reg) = self.slot_reg(slot) {
            if *ty == Type::Float {
                out.push_str(&format!("    movsd {}, xmm0\n", reg));
            } else {
                out.push_str(&format!("    mov {}, rax\n", reg));
            }
            return;
        }
        if self.is_state_slot(slot) {
            if *ty == Type::Float {
                out.push_str(&format!(
                    "    movsd [rip + __nexa_ui_state + {}], xmm0\n",
                    slot * 8
                ));
            } else {
                out.push_str(&format!(
                    "    mov [rip + __nexa_ui_state + {}], rax\n",
                    slot * 8
                ));
            }
        } else {
            store_rax(out, ty, self.offset(slot));
        }
    }

    /// The release function for a heap value type (`__nexa_release` for a
    /// string, `__nexa_release_<Name>` for a struct,
    /// `__nexa_release_array_<Elem>` for an array), or None for a value
    /// type that needs no release.
    fn release_label(ty: &Type) -> Option<String> {
        match ty {
            Type::String => Some("__nexa_release".to_string()),
            Type::Struct(name) => Some(format!("__nexa_release_{}", name)),
            Type::Enum(name, args) => {
                let mut label = format!("__nexa_release_enum_{}_{}", name, args.len());
                for arg in args {
                    label.push('_');
                    label.push_str(&Self::type_mangle(arg));
                }
                Some(label)
            }
            Type::Array(elem) => Some(format!(
                "__nexa_release_array_{}",
                Self::type_mangle(elem)
            )),
            _ => None,
        }
    }

    /// Label fragment for a type, used to name per-element array release
    /// helpers (`__nexa_release_array_<Elem>`).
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

    /// The array element types used anywhere in the program, collected
    /// from every analyzed expression type, slot type and action
    /// signature, closed under nesting (an `Array(Array(Int))` also
    /// needs the `Array(Int)` helpers), sorted by mangled name. Shared
    /// by the per-element release and append helpers.
    fn collect_array_elem_types(&self) -> Vec<Type> {
        let mut elems: Vec<Type> = reachable_types(self.analyzed)
            .into_iter()
            .filter_map(|ty| match ty {
                Type::Array(elem) => Some(*elem),
                _ => None,
            })
            .collect();
        elems.sort_by_key(|ty| Self::type_mangle(ty));
        elems.dedup();
        elems
    }

    /// The enum types used anywhere in the program (the reachable
    /// closure, so payload-nested enums are included), sorted by
    /// mangled name. One release/print/equality helper set and one
    /// singleton per payload-less variant is emitted per type.
    fn enum_instantiations(&self) -> Vec<Type> {
        let mut types: Vec<Type> = reachable_types(self.analyzed)
            .into_iter()
            .filter(|ty| matches!(ty, Type::Enum(_, _)))
            .collect();
        types.sort_by_key(|ty| Self::type_mangle(ty));
        types.dedup();
        types
    }

    /// The print helper label for an enum type. A non-generic enum
    /// keeps the slice-1 label (`__nexa_print_enum_Screen`).
    fn enum_print_label(ty: &Type) -> String {
        match ty {
            Type::Enum(name, args) if args.is_empty() => {
                format!("__nexa_print_enum_{}", name)
            }
            Type::Enum(name, args) => {
                let mut label = format!("__nexa_print_enum_{}_{}", name, args.len());
                for arg in args {
                    label.push('_');
                    label.push_str(&Self::type_mangle(arg));
                }
                label
            }
            _ => unreachable!("enum print label for a non-enum type"),
        }
    }

    /// The equality helper label for an enum type.
    fn enum_eq_label(ty: &Type) -> String {
        match ty {
            Type::Enum(name, args) => {
                let mut label = format!("__nexa_enum_eq_{}_{}", name, args.len());
                for arg in args {
                    label.push('_');
                    label.push_str(&Self::type_mangle(arg));
                }
                label
            }
            _ => unreachable!("enum equality label for a non-enum type"),
        }
    }

    /// Emit one element-aware release helper per array element type used
    /// in the program. `__nexa_release_array_<Elem>` decrements the
    /// refcount at [ptr - 8] and, when it reaches 0, releases each heap
    /// element and frees the 24-byte header plus the data. Plain
    /// `__nexa_release` would free the block but leak heap elements.
    ///
    /// Windows calling convention: the pointer arrives in rcx, and every
    /// call needs the 32-byte shadow space plus a 16-byte aligned stack.
    /// The heap-element path pushes three callee-saved registers (24
    /// bytes, so rsp is aligned) and reserves the 32-byte shadow space
    /// below them, so the element-release and free calls cannot overwrite
    /// the saved registers. The value-element path reserves 40 bytes
    /// (32 shadow + 8 alignment) around the free call.
    fn emit_array_release_helpers(&self, out: &mut String) {
        for elem in self.collect_array_elem_types() {
            let name = Self::type_mangle(&elem);
            out.push_str(&format!(
                ".globl __nexa_release_array_{}\n__nexa_release_array_{}:\n",
                name, name
            ));
            out.push_str("    test rcx, rcx\n");
            out.push_str(&format!("    jz .Lrelarr_{}_done\n", name));
            out.push_str("    cmp qword ptr [rcx - 8], 0\n");
            out.push_str(&format!("    je .Lrelarr_{}_done\n", name));
            out.push_str("    dec qword ptr [rcx - 8]\n");
            out.push_str(&format!("    jnz .Lrelarr_{}_done\n", name));
            if let Some(label) = Self::release_label(&elem) {
                // Heap elements: release each one, then free the block.
                // rbx = data pointer, r12 = length, r13 = index; the
                // element release preserves the callee-saved registers.
                // A one-element array is a chain link (an enum payload
                // holding `[List]`, say): free the block and tail-jump
                // to the element's release, so a deep chain releases
                // in constant stack instead of recursing per link. The
                // element pointer waits above the shadow space.
                out.push_str(&format!(
                    "    cmp qword ptr [rcx - 24], 1\n    jne .Lrelarr_{}_many\n",
                    name
                ));
                out.push_str("    mov rax, [rcx]\n");
                out.push_str("    sub rsp, 40\n    mov [rsp + 32], rax\n");
                out.push_str("    lea rcx, [rcx - 24]\n    call free\n");
                out.push_str("    mov rcx, [rsp + 32]\n    add rsp, 40\n");
                out.push_str(&format!("    jmp {}\n", label));
                out.push_str(&format!(".Lrelarr_{}_many:\n", name));
                out.push_str("    push rbx\n    push r12\n    push r13\n");
                out.push_str("    mov rbx, rcx\n    sub rsp, 32\n");
                out.push_str("    mov r12, [rbx - 24]\n");
                out.push_str("    xor r13, r13\n");
                out.push_str(&format!(".Lrelarr_{}_loop:\n", name));
                out.push_str("    cmp r13, r12\n");
                out.push_str(&format!("    jae .Lrelarr_{}_free\n", name));
                out.push_str("    mov rcx, [rbx + r13 * 8]\n");
                out.push_str(&format!("    call {}\n", label));
                out.push_str("    inc r13\n");
                out.push_str(&format!("    jmp .Lrelarr_{}_loop\n", name));
                out.push_str(&format!(".Lrelarr_{}_free:\n", name));
                out.push_str("    lea rcx, [rbx - 24]\n    call free\n");
                out.push_str("    add rsp, 32\n    pop r13\n    pop r12\n    pop rbx\n");
            } else {
                // Value elements need no per-element release.
                out.push_str("    sub rsp, 40\n");
                out.push_str("    lea rcx, [rcx - 24]\n    call free\n");
                out.push_str("    add rsp, 40\n");
            }
            out.push_str(&format!(".Lrelarr_{}_done:\n    ret\n", name));
        }
    }

    /// Emit one append helper per array element type used in the
    /// program. `__nexa_append_array_<Elem>(array, value)` returns the
    /// (possibly new) array data pointer. The value is passed by its
    /// 8 bytes in rdx (a Float's bits), so the helper is the same shape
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
    /// `__nexa_runtime_error`.
    ///
    /// Windows calling convention: the array arrives in rcx, the value
    /// in rdx, the call site's error location in r8 (saved at
    /// [rsp + 32], above the shadow space). Five callee-saved pushes
    /// (40 bytes) leave rsp 16-byte aligned, so the 32-byte shadow
    /// space below them keeps the malloc/memcpy/free/retain calls
    /// aligned; the extra 16 bytes for the location keep it so.
    fn emit_array_append_helpers(&self, out: &mut String) {
        for elem in self.collect_array_elem_types() {
            let name = Self::type_mangle(&elem);
            out.push_str(&format!(
                ".globl __nexa_append_array_{}\n__nexa_append_array_{}:\n",
                name, name
            ));
            out.push_str("    push rbx\n    push r12\n    push r13\n    push r14\n    push r15\n");
            out.push_str("    sub rsp, 48\n    mov [rsp + 32], r8\n");
            out.push_str("    mov rbx, rcx\n");
            out.push_str("    mov r13, rdx\n");
            out.push_str("    mov r12, [rbx - 24]\n");
            out.push_str("    mov rcx, [rbx - 16]\n");
            out.push_str("    cmp qword ptr [rbx - 8], 1\n");
            out.push_str(&format!("    jne .Lappend_{}_grow\n", name));
            out.push_str("    cmp r12, rcx\n");
            out.push_str(&format!("    jae .Lappend_{}_grow\n", name));
            out.push_str("    mov [rbx + r12 * 8], r13\n");
            out.push_str("    inc qword ptr [rbx - 24]\n");
            out.push_str("    mov rax, rbx\n");
            out.push_str(&format!("    jmp .Lappend_{}_done\n", name));
            out.push_str(&format!(".Lappend_{}_grow:\n", name));
            out.push_str("    mov rax, rcx\n");
            out.push_str("    shl rax, 1\n");
            out.push_str(&format!("    jo .Lappend_{}_overflow\n", name));
            out.push_str("    cmp rax, 16\n");
            out.push_str(&format!("    jae .Lappend_{}_cap_ok\n", name));
            out.push_str("    mov rax, 16\n");
            out.push_str(&format!(".Lappend_{}_cap_ok:\n", name));
            out.push_str("    mov r14, rax\n");
            out.push_str("    mov rax, r14\n");
            out.push_str("    shl rax, 3\n");
            out.push_str(&format!("    jo .Lappend_{}_overflow\n", name));
            out.push_str("    add rax, 24\n");
            out.push_str(&format!("    jo .Lappend_{}_overflow\n", name));
            out.push_str("    mov rcx, rax\n");
            out.push_str("    call malloc\n");
            out.push_str("    test rax, rax\n");
            out.push_str(&format!("    jz .Lappend_{}_oom\n", name));
            out.push_str("    mov r15, rax\n");
            out.push_str("    lea rcx, [r15 + 24]\n");
            out.push_str("    mov rdx, rbx\n");
            out.push_str("    mov r8, r12\n");
            out.push_str("    shl r8, 3\n");
            out.push_str("    call memcpy\n");
            out.push_str("    mov [r15 + 24 + r12 * 8], r13\n");
            out.push_str("    mov rax, r12\n");
            out.push_str("    inc rax\n");
            out.push_str("    mov [r15], rax\n");
            out.push_str("    mov [r15 + 8], r14\n");
            out.push_str("    mov qword ptr [r15 + 16], 1\n");
            out.push_str("    cmp qword ptr [rbx - 8], 1\n");
            out.push_str(&format!("    jne .Lappend_{}_shared\n", name));
            out.push_str("    lea rcx, [rbx - 24]\n");
            out.push_str("    call free\n");
            out.push_str(&format!("    jmp .Lappend_{}_ret\n", name));
            out.push_str(&format!(".Lappend_{}_shared:\n", name));
            out.push_str("    dec qword ptr [rbx - 8]\n");
            if Self::release_label(&elem).is_some() {
                // The old block survives and keeps its element
                // references; the new block is an additional owner, so
                // retain each copied heap element. r13 (the value) is
                // already stored, so it serves as the loop index.
                out.push_str("    xor r13, r13\n");
                out.push_str(&format!(".Lappend_{}_retain:\n", name));
                out.push_str("    cmp r13, r12\n");
                out.push_str(&format!("    jae .Lappend_{}_ret\n", name));
                out.push_str("    mov rcx, [r15 + 24 + r13 * 8]\n");
                out.push_str("    call __nexa_retain\n");
                out.push_str("    inc r13\n");
                out.push_str(&format!("    jmp .Lappend_{}_retain\n", name));
            }
            out.push_str(&format!(".Lappend_{}_ret:\n", name));
            out.push_str("    lea rax, [r15 + 24]\n");
            out.push_str(&format!(".Lappend_{}_done:\n", name));
            out.push_str("    add rsp, 48\n");
            out.push_str("    pop r15\n    pop r14\n    pop r13\n    pop r12\n    pop rbx\n");
            out.push_str("    ret\n");
            out.push_str(&format!(".Lappend_{}_overflow:\n", name));
            out.push_str("    lea rcx, [rip + .Lerr_arr_size]\n");
            out.push_str("    mov rdx, [rsp + 32]\n");
            out.push_str("    call __nexa_runtime_error\n");
            out.push_str(&format!(".Lappend_{}_oom:\n", name));
            out.push_str("    lea rcx, [rip + .Lerr_oom]\n");
            out.push_str("    mov rdx, [rsp + 32]\n");
            out.push_str("    call __nexa_runtime_error\n");
        }
    }

    /// Emit the release of the heap value whose pointer is in rcx. A
    /// no-op for value types. The call may clobber the caller-saved xmm
    /// registers, so this function's float registers are spilled around it.
    fn emit_release_rcx(&self, ty: &Type, out: &mut String) {
        if let Some(label) = Self::release_label(ty) {
            self.spill_float_regs(out);
            out.push_str(&format!("    call {}\n", label));
            self.reload_float_regs(out);
        }
    }

    /// After storing a heap value, retain it when the value was borrowed
    /// from somewhere else (a variable or a field): the buffer now has two
    /// owners. A fresh allocation (a concatenation, a struct literal) is
    /// already owned, and a literal is immortal, so neither is retained.
    /// `rax` still holds the pointer after `store_slot`.
    fn retain_heap_copy(&self, value: &Expr, ty: &Type, out: &mut String) {
        if ty.is_heap() && self.owned_heap_type(value).is_none()
        {
            self.spill_float_regs(out);
            out.push_str("    mov rcx, rax\n    call __nexa_retain\n");
            self.reload_float_regs(out);
        }
    }

    /// Store the value in `rax` into a slot, releasing the heap value the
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
        out.push_str("    push rax\n");
        if self.owned_heap_type(value).is_none() {
            self.spill_float_regs(out);
            out.push_str("    mov rcx, [rsp]\n    call __nexa_retain\n");
            self.reload_float_regs(out);
        }
        let loc = self.slot_location(slot);
        out.push_str(&format!("    mov rcx, {}\n", loc));
        self.emit_release_rcx(ty, out);
        out.push_str("    pop rax\n");
        self.store_slot(out, ty, slot);
    }

    /// Store the value in `rax`/`xmm0` into a slot, always retaining
    /// a heap value first and releasing the slot's old heap value.
    /// Used for match payload bindings, whose value is borrowed from
    /// the target block.
    fn store_replacing_raw(&self, ty: &Type, slot: usize, out: &mut String) {
        if !ty.is_heap() {
            self.store_slot(out, ty, slot);
            return;
        }
        out.push_str("    push rax\n");
        self.spill_float_regs(out);
        out.push_str("    mov rcx, [rsp]\n    call __nexa_retain\n");
        self.reload_float_regs(out);
        let loc = self.slot_location(slot);
        out.push_str(&format!("    mov rcx, {}\n", loc));
        self.emit_release_rcx(ty, out);
        out.push_str("    pop rax\n");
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
        } else if let Some((enum_name, variant)) = self.enum_value_of(expr) {
            // A payload-carrying variant allocates a fresh block the
            // caller owns; a payload-less variant is its immortal
            // singleton, borrowed like a string literal.
            let carries_payload = self
                .analyzed
                .enums
                .get(&enum_name)
                .and_then(|def| def.payload_of(&variant))
                .is_some_and(|payload| !payload.is_empty());
            if carries_payload {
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

    /// Heap-typed frame slots declared in these statements (strings and
    /// structs, including nested blocks). UI `state` declarations
    /// never appear in these statements, so state is never released
    /// here; a top-level (global) variable declared in `main`'s
    /// statements is released at main's exit.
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
                        // Payload bindings are owned slots: the arm
                        // releases them at its end, and the function
                        // exit releases them on a `return` path.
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
            let loc = self.slot_location(*slot);
            let ty = self.analyzed.slot_types.get(*slot).cloned();
            if let Some(ty) = ty {
                out.push_str(&format!("    mov rcx, {}\n", loc));
                self.emit_release_rcx(&ty, out);
            }
        }
    }

    /// Emit one release helper per struct type. `__nexa_release_<Name>`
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
                ".globl __nexa_release_{}\n__nexa_release_{}:\n",
                name, name
            ));
            out.push_str("    test rcx, rcx\n");
            out.push_str(&format!("    jz .Lrel_{}_done\n", name));
            out.push_str("    cmp qword ptr [rcx - 8], 0\n");
            out.push_str(&format!("    je .Lrel_{}_done\n", name));
            out.push_str("    dec qword ptr [rcx - 8]\n");
            out.push_str(&format!("    jnz .Lrel_{}_done\n", name));
            let heap_fields: Vec<(usize, String)> = def
                .fields
                .iter()
                .enumerate()
                .filter_map(|(i, (_, field_ty))| {
                    Self::release_label(field_ty).map(|label| (i, label))
                })
                .collect();
            if heap_fields.is_empty() {
                out.push_str("    sub rsp, 40\n    lea rcx, [rcx - 8]\n    call free\n    add rsp, 40\n");
            } else {
                out.push_str("    push rbx\n    push r12\n    mov rbx, rcx\n    sub rsp, 40\n");
                let (last, rest) = heap_fields.split_last().unwrap();
                for (i, label) in rest {
                    out.push_str(&format!(
                        "    mov rcx, [rbx + {}]\n    call {}\n",
                        8 * i,
                        label
                    ));
                }
                // Save the last heap field, free the block, then
                // tail-jump to its release.
                out.push_str(&format!("    mov r12, [rbx + {}]\n", 8 * last.0));
                out.push_str("    lea rcx, [rbx - 8]\n    call free\n");
                out.push_str("    mov rcx, r12\n    add rsp, 40\n    pop r12\n    pop rbx\n");
                out.push_str(&format!("    jmp {}\n", last.1));
            }
            out.push_str(&format!(".Lrel_{}_done:\n    ret\n", name));
        }
    }

    /// Emit one print helper per struct type. `__nexa_print_<Name>`
    /// prints `Name{f1: v1, f2: v2}` (field names, matching NEXA literal
    /// syntax) with NO trailing newline; the `print()` call site adds
    /// it with `putchar('\n')`. A null pointer prints `null`. Nested
    /// structs recurse; string fields print unquoted; float fields use
    /// the shared `__nexa_format_float` so whole values show as `4.0`.
    ///
    /// Windows calling convention: the struct pointer arrives in rcx,
    /// and every call needs the 32-byte shadow space plus a 16-byte
    /// aligned stack. The frame reserves 80 bytes: the shadow space
    /// plus a 48-byte buffer for float fields at [rsp + 32].
    fn emit_struct_print_helpers(&mut self, out: &mut String) {
        let mut names: Vec<&String> = self.analyzed.structs.keys().collect();
        names.sort();
        for name in names {
            let def = &self.analyzed.structs[name];
            out.push_str(&format!(
                ".globl __nexa_print_{}\n__nexa_print_{}:\n",
                name, name
            ));
            out.push_str("    test rcx, rcx\n");
            out.push_str(&format!("    jz .Lprint_{}_null\n", name));
            out.push_str("    push rbx\n    mov rbx, rcx\n    sub rsp, 80\n");
            let open = self.intern_string(&format!("{}{{", name));
            out.push_str(&format!(
                "    lea rcx, [rip + .LC_fmt_str]\n    lea rdx, [rip + {}]\n    call printf\n",
                open
            ));
            for (i, (field_name, field_ty)) in def.fields.iter().enumerate() {
                if i > 0 {
                    let sep = self.intern_string(", ");
                    out.push_str(&format!(
                        "    lea rcx, [rip + .LC_fmt_str]\n    lea rdx, [rip + {}]\n    call printf\n",
                        sep
                    ));
                }
                let field_lbl = self.intern_string(&format!("{}: ", field_name));
                out.push_str(&format!(
                    "    lea rcx, [rip + .LC_fmt_str]\n    lea rdx, [rip + {}]\n    call printf\n",
                    field_lbl
                ));
                match field_ty {
                    Type::Int | Type::Bool => {
                        if *field_ty == Type::Bool {
                            out.push_str(&format!(
                                "    mov rax, [rbx + {}]\n    test rax, rax\n    jz .Lprint_{}_f{}_false\n    lea rdx, [rip + .LC_bool_true]\n    jmp .Lprint_{}_f{}_done\n.Lprint_{}_f{}_false:\n    lea rdx, [rip + .LC_bool_false]\n.Lprint_{}_f{}_done:\n    lea rcx, [rip + .LC_fmt_str]\n    call printf\n",
                                8 * i, name, i, name, i, name, i, name, i
                            ));
                        } else {
                            out.push_str(&format!(
                                "    lea rcx, [rip + .LC_fmt_int_plain]\n    mov rdx, [rbx + {}]\n    call printf\n",
                                8 * i
                            ));
                        }
                    }
                    Type::Float => {
                        out.push_str(&format!(
                            "    movsd xmm0, [rbx + {}]\n    lea rcx, [rsp + 32]\n    call __nexa_format_float\n    lea rcx, [rip + .LC_fmt_str]\n    lea rdx, [rsp + 32]\n    call printf\n",
                            8 * i
                        ));
                    }
                    Type::String => {
                        out.push_str(&format!(
                            "    lea rcx, [rip + .LC_fmt_str]\n    mov rdx, [rbx + {}]\n    call printf\n",
                            8 * i
                        ));
                    }
                    Type::Struct(nested) => {
                        out.push_str(&format!(
                            "    mov rcx, [rbx + {}]\n    call __nexa_print_{}\n",
                            8 * i, nested
                        ));
                    }
                    Type::Enum(_, _) => {
                        out.push_str(&format!(
                            "    mov rcx, [rbx + {}]\n    call {}\n",
                            8 * i,
                            Self::enum_print_label(field_ty)
                        ));
                    }
                    _ => unreachable!("struct fields are Int/Float/String/Bool/struct/enum"),
                }
            }
            let close = self.intern_string("}");
            out.push_str(&format!(
                "    lea rcx, [rip + .LC_fmt_str]\n    lea rdx, [rip + {}]\n    call printf\n",
                close
            ));
            out.push_str("    add rsp, 80\n    pop rbx\n    ret\n");
            // The null path runs with the entry stack (no shadow space
            // reserved yet), so reserve 40 bytes first: the 32-byte
            // shadow space printf needs — a variadic callee spills its
            // register arguments into the caller's home space, which
            // would otherwise overwrite this function's return
            // address — plus 8 to keep the stack 16-byte aligned at
            // the call.
            out.push_str(&format!(
                ".Lprint_{}_null:\n    sub rsp, 40\n    lea rcx, [rip + .LC_fmt_str]\n    lea rdx, [rip + .LC_struct_null]\n    call printf\n    add rsp, 40\n    ret\n",
                name
            ));
        }
    }

    /// Emit one equality helper per struct type. `__nexa_struct_eq_<Name>`
    /// compares two struct pointers field by field and returns 1 when
    /// equal, 0 otherwise. Both null counts as equal, one null as
    /// unequal. Int/Bool fields compare as integers; float fields use
    /// `ucomisd` with the parity check so NaN != NaN; string fields use
    /// `__nexa_str_eq`; nested structs recurse.
    ///
    /// The pointers arrive in rcx/rdx and are kept in the callee-saved
    /// rbx/r12 across the field calls. The frame reserves 40 bytes: the
    /// 32-byte shadow space plus 8 to keep the stack 16-byte aligned at
    /// the calls (two pushes leave rsp 8 mod 16).
    fn emit_struct_eq_helpers(&self, out: &mut String) {
        let mut names: Vec<&String> = self.analyzed.structs.keys().collect();
        names.sort();
        for name in names {
            let def = &self.analyzed.structs[name];
            out.push_str(&format!(
                ".globl __nexa_struct_eq_{}\n__nexa_struct_eq_{}:\n",
                name, name
            ));
            out.push_str("    test rcx, rcx\n");
            out.push_str(&format!("    jnz .Leq_{}_both\n", name));
            out.push_str("    test rdx, rdx\n");
            out.push_str(&format!("    jz .Leq_{}_bothnull\n", name));
            out.push_str("    xor eax, eax\n    ret\n");
            out.push_str(&format!(".Leq_{}_bothnull:\n    mov eax, 1\n    ret\n", name));
            out.push_str(&format!(".Leq_{}_both:\n", name));
            out.push_str("    test rdx, rdx\n");
            out.push_str(&format!("    jnz .Leq_{}_compare\n", name));
            out.push_str("    xor eax, eax\n    ret\n");
            out.push_str(&format!(".Leq_{}_compare:\n", name));
            out.push_str("    push rbx\n    push r12\n    mov rbx, rcx\n    mov r12, rdx\n    sub rsp, 40\n");
            for (i, (_, field_ty)) in def.fields.iter().enumerate() {
                match field_ty {
                    Type::Int | Type::Bool => {
                        out.push_str(&format!(
                            "    mov rax, [rbx + {}]\n    cmp rax, [r12 + {}]\n    jne .Leq_{}_false\n",
                            8 * i, 8 * i, name
                        ));
                    }
                    Type::Float => {
                        out.push_str(&format!(
                            "    movsd xmm0, [rbx + {}]\n    ucomisd xmm0, [r12 + {}]\n    jp .Leq_{}_false\n    jne .Leq_{}_false\n",
                            8 * i, 8 * i, name, name
                        ));
                    }
                    Type::String => {
                        out.push_str(&format!(
                            "    mov rcx, [rbx + {}]\n    mov rdx, [r12 + {}]\n    call __nexa_str_eq\n    test eax, eax\n    jz .Leq_{}_false\n",
                            8 * i, 8 * i, name
                        ));
                    }
                    Type::Struct(nested) => {
                        out.push_str(&format!(
                            "    mov rcx, [rbx + {}]\n    mov rdx, [r12 + {}]\n    call __nexa_struct_eq_{}\n    test eax, eax\n    jz .Leq_{}_false\n",
                            8 * i, 8 * i, nested, name
                        ));
                    }
                    Type::Enum(_, _) => {
                        // Enum equality is tag + payload, via the
                        // enum's equality helper.
                        out.push_str(&format!(
                            "    mov rcx, [rbx + {}]\n    mov rdx, [r12 + {}]\n    call {}\n    test eax, eax\n    jz .Leq_{}_false\n",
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
                "    mov eax, 1\n    add rsp, 40\n    pop r12\n    pop rbx\n    ret\n.Leq_{}_false:\n    xor eax, eax\n    add rsp, 40\n    pop r12\n    pop rbx\n    ret\n",
                name
            ));
        }
    }

    /// The singleton label for one payload-less variant of an enum
    /// type. The block is `[refcount = 0][tag][0...]` in `.data`
    /// (sized like every value of the type); the value points at the
    /// tag (label + 8), so the refcount sits at [ptr - 8] like every
    /// other heap value, and 0 makes it immortal. A non-generic enum
    /// keeps the slice-1 label (`__nexa_enum_Screen_List`).
    fn enum_singleton_label(ty: &Type, variant: &str) -> String {
        match ty {
            Type::Enum(name, args) if args.is_empty() => {
                format!("__nexa_enum_{}_{}", name, variant)
            }
            Type::Enum(name, args) => {
                let mut label = format!("__nexa_enum_{}_{}", name, args.len());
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
    /// every enum type used in the program.
    fn emit_enum_data(analyzed: &AnalyzedProgram, data: &mut String) {
        let mut types: Vec<Type> = reachable_types(analyzed)
            .into_iter()
            .filter(|ty| matches!(ty, Type::Enum(_, _)))
            .collect();
        types.sort_by_key(|ty| Self::type_mangle(ty));
        types.dedup();
        for ty in &types {
            let Type::Enum(name, _) = ty else { unreachable!() };
            let def = &analyzed.enums[name];
            for (tag, variant) in def.variants.iter().enumerate() {
                if !variant.payload.is_empty() {
                    continue;
                }
                data.push_str("    .balign 8\n");
                data.push_str(&format!(
                    "{}:\n    .quad 0\n    .quad {}\n",
                    Self::enum_singleton_label(ty, &variant.name),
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

    /// A stack-overflow guard for the recursive enum helpers: a
    /// skewed (branching) value recurses per level in print/== and
    /// in the non-tail payload releases, so check the recorded stack
    /// limit and trap cleanly instead of segfaulting. A straight
    /// chain never recurses (tail jumps), so it never trips this.
    /// Clobbers rax only; the argument registers survive.
    fn emit_helper_stack_check(&mut self, out: &mut String) {
        let ok = self.label("helper_stack_ok");
        out.push_str("    lea rax, [rsp - 256]\n");
        out.push_str("    cmp rax, [rip + __nexa_stack_limit]\n");
        out.push_str(&format!("    jae {}\n", ok));
        out.push_str("    sub rsp, 40\n");
        out.push_str("    lea rcx, [rip + .Lerr_stack_overflow]\n");
        out.push_str("    mov rdx, 36\n");
        out.push_str("    call __nexa_runtime_error\n");
        out.push_str(&format!("{}:\n", ok));
    }

    /// Emit one release, print and equality helper per enum type
    /// used in the program.
    ///
    /// Release (`__nexa_release_enum_<Name>_<argc>...`) follows the
    /// struct shape — null and immortal (refcount 0, the singletons)
    /// are no-ops, the count decrements, and at 0 the taken
    /// variant's heap payloads are released and the block freed. The
    /// last heap payload is released by a tail jump after the block
    /// is freed, so releasing a deep `List` chain runs in constant
    /// stack. Print (`__nexa_print_enum_<Name>...`) prints
    /// `Shape.Circle(2.0)` / `Screen.List` with no trailing newline;
    /// a null pointer prints `null`. Equality
    /// (`__nexa_enum_eq_<Name>_<argc>...`) is tag + payload,
    /// recursing into struct/enum/string payloads, with the last
    /// recursive payload compared by a tail jump for the same
    /// constant-stack reason.
    fn emit_enum_helpers(&mut self, out: &mut String) {
        for ty in self.enum_instantiations() {
            let Type::Enum(name, args) = &ty else { unreachable!() };
            let name = name.clone();
            let def = self.analyzed.enums[&name].instantiated(args);
            let release_label = Self::release_label(&ty).unwrap();
            let print_label = Self::enum_print_label(&ty);
            let eq_label = Self::enum_eq_label(&ty);
            let suffix = Self::type_mangle(&ty);

            // ---- release ----
            out.push_str(&format!(".globl {0}\n{0}:\n", release_label));
            out.push_str("    test rcx, rcx\n");
            out.push_str(&format!("    jz .Lrelenum_{}_done\n", suffix));
            out.push_str("    cmp qword ptr [rcx - 8], 0\n");
            out.push_str(&format!("    je .Lrelenum_{}_done\n", suffix));
            out.push_str("    dec qword ptr [rcx - 8]\n");
            out.push_str(&format!("    jnz .Lrelenum_{}_done\n", suffix));
            let any_heap = def
                .variants
                .iter()
                .any(|v| v.payload.iter().any(|t| t.is_heap()));
            if !any_heap {
                out.push_str("    sub rsp, 40\n    lea rcx, [rcx - 8]\n    call free\n    add rsp, 40\n");
            } else {
                self.emit_helper_stack_check(out);
                out.push_str("    push rbx\n    push r12\n    mov rbx, rcx\n    sub rsp, 40\n");
                for (tag, variant) in def.variants.iter().enumerate() {
                    let heap_payloads: Vec<(usize, String)> = variant
                        .payload
                        .iter()
                        .enumerate()
                        .filter_map(|(i, t)| {
                            Self::release_label(t).map(|label| (i, label))
                        })
                        .collect();
                    if heap_payloads.is_empty() {
                        continue;
                    }
                    let next = format!(".Lrelenum_{}_v{}", suffix, tag);
                    out.push_str(&format!(
                        "    cmp qword ptr [rbx], {}\n    jne {}\n",
                        tag, next
                    ));
                    let (last, rest) = heap_payloads.split_last().unwrap();
                    for (i, label) in rest {
                        out.push_str(&format!(
                            "    mov rcx, [rbx + {}]\n    call {}\n",
                            8 + 8 * i,
                            label
                        ));
                    }
                    out.push_str(&format!("    mov r12, [rbx + {}]\n", 8 + 8 * last.0));
                    out.push_str("    lea rcx, [rbx - 8]\n    call free\n");
                    out.push_str("    mov rcx, r12\n    add rsp, 40\n    pop r12\n    pop rbx\n");
                    out.push_str(&format!("    jmp {}\n", last.1));
                    out.push_str(&format!("{}:\n", next));
                }
                out.push_str("    lea rcx, [rbx - 8]\n    call free\n    add rsp, 40\n    pop r12\n    pop rbx\n");
            }
            out.push_str(&format!(".Lrelenum_{}_done:\n    ret\n", suffix));

            // ---- print ----
            out.push_str(&format!(".globl {0}\n{0}:\n", print_label));
            out.push_str("    test rcx, rcx\n");
            out.push_str(&format!("    jz .Lprintenum_{}_null\n", suffix));
            self.emit_helper_stack_check(out);
            out.push_str("    push rbx\n    mov rbx, rcx\n    sub rsp, 80\n");
            for (tag, variant) in def.variants.iter().enumerate() {
                out.push_str(&format!(
                    "    cmp qword ptr [rbx], {}\n    jne .Lprintenum_{}_v{}\n",
                    tag, suffix, tag
                ));
                let head = if variant.payload.is_empty() {
                    format!("{}.{}", name, variant.name)
                } else {
                    format!("{}.{}(", name, variant.name)
                };
                let head_label = self.intern_string(&head);
                out.push_str(&format!(
                    "    lea rcx, [rip + .LC_fmt_str]\n    lea rdx, [rip + {}]\n    xor eax, eax\n    call printf\n",
                    head_label
                ));
                for (i, payload_ty) in variant.payload.iter().enumerate() {
                    if i > 0 {
                        let sep = self.intern_string(", ");
                        out.push_str(&format!(
                            "    lea rcx, [rip + .LC_fmt_str]\n    lea rdx, [rip + {}]\n    xor eax, eax\n    call printf\n",
                            sep
                        ));
                    }
                    let off = 8 + 8 * i;
                    match payload_ty {
                        Type::Int => {
                            out.push_str(&format!(
                                "    lea rcx, [rip + .LC_fmt_int_plain]\n    mov rdx, [rbx + {}]\n    xor eax, eax\n    call printf\n",
                                off
                            ));
                        }
                        Type::Bool => {
                            out.push_str(&format!(
                                "    mov rax, [rbx + {}]\n    test rax, rax\n    jz .Lprintenum_{}_v{}_p{}_false\n    lea rdx, [rip + .LC_bool_true]\n    jmp .Lprintenum_{}_v{}_p{}_done\n.Lprintenum_{}_v{}_p{}_false:\n    lea rdx, [rip + .LC_bool_false]\n.Lprintenum_{}_v{}_p{}_done:\n    lea rcx, [rip + .LC_fmt_str]\n    xor eax, eax\n    call printf\n",
                                off, suffix, tag, i, suffix, tag, i, suffix, tag, i, suffix, tag, i
                            ));
                        }
                        Type::Float => {
                            out.push_str(&format!(
                                "    movsd xmm0, [rbx + {}]\n    lea rcx, [rsp + 32]\n    call __nexa_format_float\n    lea rcx, [rip + .LC_fmt_str]\n    lea rdx, [rsp + 32]\n    call printf\n",
                                off
                            ));
                        }
                        Type::String => {
                            out.push_str(&format!(
                                "    lea rcx, [rip + .LC_fmt_str]\n    mov rdx, [rbx + {}]\n    xor eax, eax\n    call printf\n",
                                off
                            ));
                        }
                        Type::Struct(nested) => {
                            out.push_str(&format!(
                                "    mov rcx, [rbx + {}]\n    call __nexa_print_{}\n",
                                off, nested
                            ));
                        }
                        Type::Enum(_, _) => {
                            out.push_str(&format!(
                                "    mov rcx, [rbx + {}]\n    call {}\n",
                                off,
                                Self::enum_print_label(payload_ty)
                            ));
                        }
                        // An array payload cannot be printed (the
                        // analyzer rejects printing such an enum), so
                        // this arm is unreachable; it only keeps the
                        // helper assemblable.
                        _ => {
                            let dots = self.intern_string("[...]");
                            out.push_str(&format!(
                                "    lea rcx, [rip + .LC_fmt_str]\n    lea rdx, [rip + {}]\n    xor eax, eax\n    call printf\n",
                                dots
                            ));
                        }
                    }
                }
                if !variant.payload.is_empty() {
                    let close = self.intern_string(")");
                    out.push_str(&format!(
                        "    lea rcx, [rip + .LC_fmt_str]\n    lea rdx, [rip + {}]\n    xor eax, eax\n    call printf\n",
                        close
                    ));
                }
                out.push_str(&format!("    jmp .Lprintenum_{}_done\n", suffix));
                out.push_str(&format!(".Lprintenum_{}_v{}:\n", suffix, tag));
            }
            out.push_str(&format!(
                ".Lprintenum_{}_done:\n    add rsp, 80\n    pop rbx\n    ret\n",
                suffix
            ));
            out.push_str(&format!(
                ".Lprintenum_{}_null:\n    sub rsp, 40\n    lea rcx, [rip + .LC_fmt_str]\n    lea rdx, [rip + .LC_struct_null]\n    call printf\n    add rsp, 40\n    ret\n",
                suffix
            ));

            // ---- equality ----
            out.push_str(&format!(".globl {0}\n{0}:\n", eq_label));
            out.push_str("    test rcx, rcx\n");
            out.push_str(&format!("    jnz .Leqenum_{}_both\n", suffix));
            out.push_str("    test rdx, rdx\n");
            out.push_str(&format!("    jz .Leqenum_{}_bothnull\n", suffix));
            out.push_str("    xor eax, eax\n    ret\n");
            out.push_str(&format!(
                ".Leqenum_{}_bothnull:\n    mov eax, 1\n    ret\n",
                suffix
            ));
            out.push_str(&format!(".Leqenum_{}_both:\n", suffix));
            out.push_str("    test rdx, rdx\n");
            out.push_str(&format!("    jnz .Leqenum_{}_compare\n", suffix));
            out.push_str("    xor eax, eax\n    ret\n");
            out.push_str(&format!(".Leqenum_{}_compare:\n", suffix));
            self.emit_helper_stack_check(out);
            out.push_str("    push rbx\n    push r12\n    sub rsp, 40\n");
            out.push_str("    mov rbx, rcx\n    mov r12, rdx\n");
            out.push_str("    mov rax, [rbx]\n    cmp rax, [r12]\n");
            out.push_str(&format!("    jne .Leqenum_{}_false\n", suffix));
            for (tag, variant) in def.variants.iter().enumerate() {
                if variant.payload.is_empty() {
                    continue;
                }
                let next = format!(".Leqenum_{}_v{}", suffix, tag);
                out.push_str(&format!(
                    "    cmp qword ptr [rbx], {}\n    jne {}\n",
                    tag, next
                ));
                // The last recursive payload (string/struct/enum) is
                // compared by a tail jump once everything else is
                // known equal, so a deep chain compares in constant
                // stack. Payload comparisons are pure, so checking
                // the later scalar payloads first is unobservable.
                let tail_index = variant.payload.iter().rposition(|t| {
                    matches!(t, Type::String | Type::Struct(_) | Type::Enum(_, _))
                });
                for (i, payload_ty) in variant.payload.iter().enumerate() {
                    if Some(i) == tail_index {
                        continue;
                    }
                    let off = 8 + 8 * i;
                    match payload_ty {
                        Type::Int | Type::Bool => {
                            out.push_str(&format!(
                                "    mov rax, [rbx + {}]\n    cmp rax, [r12 + {}]\n    jne .Leqenum_{}_false\n",
                                off, off, suffix
                            ));
                        }
                        Type::Float => {
                            out.push_str(&format!(
                                "    movsd xmm0, [rbx + {}]\n    ucomisd xmm0, [r12 + {}]\n    jp .Leqenum_{}_false\n    jne .Leqenum_{}_false\n",
                                off, off, suffix, suffix
                            ));
                        }
                        Type::String => {
                            out.push_str(&format!(
                                "    mov rcx, [rbx + {}]\n    mov rdx, [r12 + {}]\n    call __nexa_str_eq\n    test eax, eax\n    jz .Leqenum_{}_false\n",
                                off, off, suffix
                            ));
                        }
                        Type::Struct(nested) => {
                            out.push_str(&format!(
                                "    mov rcx, [rbx + {}]\n    mov rdx, [r12 + {}]\n    call __nexa_struct_eq_{}\n    test eax, eax\n    jz .Leqenum_{}_false\n",
                                off, off, nested, suffix
                            ));
                        }
                        Type::Enum(_, _) => {
                            out.push_str(&format!(
                                "    mov rcx, [rbx + {}]\n    mov rdx, [r12 + {}]\n    call {}\n    test eax, eax\n    jz .Leqenum_{}_false\n",
                                off,
                                off,
                                Self::enum_eq_label(payload_ty),
                                suffix
                            ));
                        }
                        // Array payloads cannot be compared (the
                        // analyzer rejects == on such an enum);
                        // unreachable, kept assemblable.
                        _ => {
                            out.push_str(&format!("    jmp .Leqenum_{}_false\n", suffix));
                        }
                    }
                }
                if let Some(i) = tail_index {
                    let off = 8 + 8 * i;
                    let label = match &variant.payload[i] {
                        Type::String => "__nexa_str_eq".to_string(),
                        Type::Struct(nested) => format!("__nexa_struct_eq_{}", nested),
                        Type::Enum(_, _) => Self::enum_eq_label(&variant.payload[i]),
                        _ => unreachable!(),
                    };
                    out.push_str(&format!(
                        "    mov rcx, [rbx + {}]\n    mov rdx, [r12 + {}]\n",
                        off, off
                    ));
                    out.push_str("    add rsp, 40\n    pop r12\n    pop rbx\n");
                    out.push_str(&format!("    jmp {}\n", label));
                } else {
                    out.push_str(&format!("    jmp .Leqenum_{}_true\n", suffix));
                }
                out.push_str(&format!("{}:\n", next));
            }
            out.push_str(&format!(
                ".Leqenum_{}_true:\n    mov eax, 1\n    add rsp, 40\n    pop r12\n    pop rbx\n    ret\n",
                suffix
            ));
            out.push_str(&format!(
                ".Leqenum_{}_false:\n    xor eax, eax\n    add rsp, 40\n    pop r12\n    pop rbx\n    ret\n",
                suffix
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
    /// locals. Uses rax only, which holds no argument. Must run
    /// before any parameter is stored.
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
        if heap_slots.is_empty() {
            return;
        }
        out.push_str("    xor eax, eax
");
        for slot in heap_slots {
            out.push_str(&format!("    mov [rbp - {}], rax
", self.offset(slot)));
        }
    }

    /// Emit a compile-time constant value (used by constant folding).
    fn emit_const(&mut self, value: &ConstVal, out: &mut String) {
        match value {
            ConstVal::Int(v) => out.push_str(&format!("    mov rax, {}\n", v)),
            ConstVal::Bool(v) => {
                out.push_str(&format!("    mov rax, {}\n", if *v { 1 } else { 0 }))
            }
            ConstVal::Float(v) => {
                let label = self.label("float");
                self.floats.push((label.clone(), v.to_bits()));
                out.push_str(&format!("    movsd xmm0, [rip + {}]\n", label));
            }
            ConstVal::Str(v) => {
                let label = self.label("str");
                self.strings.push((label.clone(), v.clone()));
                out.push_str(&format!("    lea rax, [rip + {}]\n", label));
            }
        }
    }

    /// Memory operand for a binding: a stack slot, or the global state
    /// array for a `state` variable.
    /// The register a slot lives in, if it was allocated one.
    fn slot_reg(&self, slot: usize) -> Option<&'static str> {
        self.reg_alloc.reg(slot)
    }

    /// The operand for a slot: its register when allocated, else its
    /// memory location (the frame, or the global state array for UI
    /// state). Callers that need a `qword ptr` prefix must check
    /// `slot_reg` first: a register operand takes no size prefix.
    fn slot_location(&self, slot: usize) -> String {
        if let Some(reg) = self.slot_reg(slot) {
            return reg.to_string();
        }
        if self.is_state_slot(slot) {
            format!("[rip + __nexa_ui_state + {}]", slot * 8)
        } else {
            format!("[rbp - {}]", self.offset(slot))
        }
    }

    /// The size prefix for a memory operand (`qword ptr `), or the empty
    /// string for a register operand (which takes no size prefix).
    fn size_prefix(&self, slot: usize) -> &'static str {
        if self.slot_reg(slot).is_some() {
            ""
        } else {
            "qword ptr "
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
    /// and epilogue) and the float registers (to spill around calls).
    /// Both lists are in a deterministic order.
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

    /// The callee-saved register push list for a function: its used
    /// registers, padded to an even count with r10 so the stack stays
    /// 16-byte aligned.
    fn padded_callee_saved(int_regs: &[&'static str]) -> Vec<&'static str> {
        let mut regs: Vec<&'static str> = int_regs.to_vec();
        if regs.len() % 2 == 1 {
            regs.push("r10");
        }
        regs
    }

    /// Push the callee-saved registers this function uses, BEFORE `push
    /// rbp`, so the frame layout is unchanged. Returns the push list,
    /// for the matching pops after `leave`.
    fn push_callee_saved(int_regs: &[&'static str], out: &mut String) -> Vec<&'static str> {
        let regs = Self::padded_callee_saved(int_regs);
        for reg in &regs {
            out.push_str(&format!("    push {}\n", reg));
        }
        regs
    }

    /// Pop the registers pushed by `push_callee_saved`, in reverse order
    /// (after `leave`, before `ret`).
    fn pop_callee_saved(regs: &[&'static str], out: &mut String) {
        for reg in regs.iter().rev() {
            out.push_str(&format!("    pop {}\n", reg));
        }
    }

    /// Push the float registers this function uses, BEFORE `push rbp`
    /// (like the integer callee-saved registers). xmm6-xmm9 are
    /// callee-saved on Windows, so a function that uses them must save
    /// them here and restore them in the epilogue. There is no `push`
    /// for an xmm register: each one costs a `sub rsp, 8` plus a store.
    /// The list is padded to an even count (with a bare `sub rsp, 8`)
    /// so the stack stays 16-byte aligned. Returns the number of 8-byte
    /// slots pushed, including the padding slot if one was added.
    fn push_float_regs(float_regs: &[(usize, &'static str)], out: &mut String) -> usize {
        let mut count = 0;
        for (_, reg) in float_regs {
            out.push_str(&format!("    sub rsp, 8\n    movsd [rsp], {}\n", reg));
            count += 1;
        }
        if count % 2 == 1 {
            out.push_str("    sub rsp, 8\n");
            count += 1;
        }
        count
    }

    /// Pop the float registers pushed by `push_float_regs`, in reverse
    /// order (after `leave`, before the integer pops). `count` is the
    /// value `push_float_regs` returned, including any padding slot.
    fn pop_float_regs(count: usize, float_regs: &[(usize, &'static str)], out: &mut String) {
        // The padding slot, if one was added, is on top of the stack.
        if float_regs.len() % 2 == 1 {
            out.push_str("    add rsp, 8\n");
        }
        for (_, reg) in float_regs.iter().rev() {
            out.push_str(&format!("    movsd {}, [rsp]\n    add rsp, 8\n", reg));
        }
        debug_assert_eq!(count, float_regs.len() + float_regs.len() % 2);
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
                    out.push_str(&format!("    xor {}, {}\n", reg, reg));
                }
            }
        }
    }

    /// On Linux the float registers are caller-saved, so they are
    /// spilled to their home slots around calls. On Windows xmm6-xmm9 are
    /// callee-saved: a function saves the ones it uses in its prologue
    /// (`push_float_regs`) and restores them in its epilogue, so the
    /// callee preserves them and no spilling around calls is needed.
    fn spill_float_regs(&self, _out: &mut String) {}

    /// Reload this function's float registers from their home slots.
    /// A no-op on Windows; see `spill_float_regs`.
    fn reload_float_regs(&self, _out: &mut String) {}

    /// Peephole: `x = x +/- <expr>` on an integer or float variable updates
    /// the variable in place instead of loading, computing and storing it.
    /// For strings, `s = s + e` appends in place when the buffer is
    /// uniquely owned (see `__nexa_str_append`).
    /// Returns true when the assignment was emitted (or is a no-op).
    /// Bounds-checked element store for `a[i] = v`. The base, index and
    /// value are evaluated into temps first, then the same bounds check as
    /// the element load runs before the store. The value goes through `rcx`
    /// (or `xmm0` for floats) so `rax` keeps the index for the address.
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
        out.push_str(&format!("    mov rax, [rbp - {}]\n", index_temp));
        out.push_str("    test rax, rax\n");
        out.push_str(&format!("    js {}\n", bounds));
        out.push_str(&format!("    mov rbx, [rbp - {}]\n", base_temp));
        out.push_str("    cmp rax, [rbx - 24]\n");
        out.push_str(&format!("    jae {}\n", bounds));
        if value_ty.is_heap() {
            // A borrowed heap value gains a second owner in the array:
            // retain it first, so the release of the old element below
            // cannot free the value being stored (`a[i] = a[i]`).
            // `__nexa_retain` is a leaf that preserves rax (the index).
            if self.owned_heap_type(value).is_none() {
                self.spill_float_regs(out);
                out.push_str(&format!(
                    "    mov rcx, [rbp - {}]\n    call __nexa_retain\n",
                    value_temp
                ));
                self.reload_float_regs(out);
            }
            // Release the old element. The release call clobbers rax
            // (the index), so it is reloaded from its temp afterwards;
            // rbx (the base) is callee-saved and survives.
            out.push_str("    mov rcx, [rbx + rax * 8]\n");
            self.emit_release_rcx(&value_ty, out);
            out.push_str(&format!("    mov rax, [rbp - {}]\n", index_temp));
        }
        if value_ty == Type::Float {
            out.push_str(&format!("    movsd xmm0, [rbp - {}]\n", value_temp));
            out.push_str("    movsd [rbx + rax * 8], xmm0\n");
        } else {
            out.push_str(&format!("    mov rcx, [rbp - {}]\n", value_temp));
            out.push_str("    mov [rbx + rax * 8], rcx\n");
        }
        out.push_str(&format!("    jmp {}\n", done));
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
        let loc = self.slot_location(slot);
        if slot_ty == Some(&Type::String) {
            // Only `s = s + e` appends in place; `s = e + s` is a fresh
            // string. The helper appends in place when the buffer is
            // uniquely owned and falls back to a fresh string otherwise.
            if !is_add || !is_self(left, slot, self) {
                return false;
            }
            self.gen_expr(other, 0, out);
            self.spill_float_regs(out);
            let err_loc = self.err_loc_label(value.span());
            if self.owned_heap_type(other).is_some() {
                // The appendend is a fresh temporary the helper copies
                // from: release it after the append (stashed above the
                // 32-byte shadow space).
                out.push_str("    sub rsp, 48\n    mov [rsp + 32], rax\n");
                out.push_str(&format!(
                    "    mov rdx, rax\n    lea rcx, {loc}\n    lea r8, [rip + {err_loc}]\n    call __nexa_str_append\n"
                ));
                out.push_str("    mov rcx, [rsp + 32]\n");
                self.emit_release_rcx(&Type::String, out);
                out.push_str("    add rsp, 48\n");
            } else {
                out.push_str(&format!(
                    "    mov rdx, rax\n    lea rcx, {loc}\n    lea r8, [rip + {err_loc}]\n    call __nexa_str_append\n"
                ));
            }
            self.reload_float_regs(out);
            return true;
        }
        if is_float {
            return self.try_gen_float_self_assign(slot, &loc, is_add, other, out);
        }
        match const_eval(other) {
            // x86 add/sub immediates are imm32 (sign-extended): a
            // constant outside i32 (e.g. 2147483648) must take the
            // generic register path below.
            Some(ConstVal::Int(c)) if i32::try_from(c).is_ok() => {
                // `x = x + 0` is a no-op; anything else is one instruction.
                if c != 0 {
                    let instr = if is_add { "add" } else { "sub" };
                    out.push_str(&format!(
                        "    {} {}{}, {}\n",
                        instr,
                        self.size_prefix(slot),
                        loc,
                        c
                    ));
                    self.emit_overflow_trap(out, value.span());
                }
                true
            }
            _ => {
                self.gen_expr(other, 0, out);
                let instr = if is_add { "add" } else { "sub" };
                out.push_str(&format!(
                    "    {} {}{}, rax\n",
                    instr,
                    self.size_prefix(slot),
                    loc
                ));
                self.emit_overflow_trap(out, value.span());
                true
            }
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
        out.push_str(&format!("    mov [rbp - {}], rax\n", temp));
        let value_ty = self.gen_expr(value, depth + 1, out);
        debug_assert_eq!(value_ty, field_ty);
        if value_ty.is_heap()
            && self.owned_heap_type(value).is_none()
        {
            self.spill_float_regs(out);
            out.push_str(
                "    push rax\n    mov rcx, rax\n    call __nexa_retain\n    pop rax\n",
            );
            self.reload_float_regs(out);
        }
        out.push_str(&format!("    mov rbx, [rbp - {}]\n", temp));
        if field_ty.is_heap() {
            // Save the new value (in rax) across the release of the old
            // field value. It is stored above the 32-byte shadow space
            // (sub 40 keeps the stack aligned), so the release helper's
            // shadow-space use cannot overwrite it.
            out.push_str("    sub rsp, 40\n    mov [rsp + 32], rax\n");
            out.push_str(&format!("    mov rcx, [rbx + {}]\n", off));
            self.emit_release_rcx(&field_ty, out);
            out.push_str("    mov rax, [rsp + 32]\n    add rsp, 40\n");
        }
        if field_ty == Type::Float {
            out.push_str(&format!("    movsd [rbx + {}], xmm0\n", off));
        } else {
            out.push_str(&format!("    mov [rbx + {}], rax\n", off));
        }
    }

    /// Float half of the self-assign peephole: `x = x +/- e` becomes a
    /// load, one `addsd`/`subsd`, and a store. Unlike the integer case,
    /// `x + 0.0` is never skipped: it flips the sign of `-0.0`. When the
    /// variable lives in a register, the operation runs on the register
    /// directly (one instruction, no load/store).
    fn try_gen_float_self_assign(
        &mut self,
        slot: usize,
        loc: &str,
        is_add: bool,
        other: &Expr,
        out: &mut String,
    ) -> bool {
        let instr = if is_add { "addsd" } else { "subsd" };
        if let Some(reg) = self.slot_reg(slot) {
            match const_eval(other) {
                Some(ConstVal::Float(c)) => {
                    let label = self.label("float");
                    self.floats.push((label.clone(), c.to_bits()));
                    out.push_str(&format!("    {} {}, [rip + {}]\n", instr, reg, label));
                    true
                }
                _ => {
                    self.gen_expr(other, 0, out);
                    out.push_str(&format!("    {} {}, xmm0\n", instr, reg));
                    true
                }
            }
        } else {
            match const_eval(other) {
                Some(ConstVal::Float(c)) => {
                    let label = self.label("float");
                    self.floats.push((label.clone(), c.to_bits()));
                    out.push_str(&format!(
                        "    movsd xmm0, {loc}\n    {instr} xmm0, [rip + {label}]\n    movsd {loc}, xmm0\n"
                    ));
                    true
                }
                _ => {
                    self.gen_expr(other, 0, out);
                    if is_add {
                        out.push_str(&format!(
                            "    {instr} xmm0, {loc}\n    movsd {loc}, xmm0\n"
                        ));
                    } else {
                        out.push_str(&format!(
                            "    movsd xmm1, xmm0\n    movsd xmm0, {loc}\n    subsd xmm0, xmm1\n    movsd {loc}, xmm0\n"
                        ));
                    }
                    true
                }
            }
        }
    }

    /// Emit `rax = rax / c` or `rax = rax % c` for a constant divisor `c`
    /// (c != 0) without `idiv`: powers of two become shifts, other
    /// constants become a multiply by a magic number. Division by -1 traps
    /// on `i64::MIN` and division by `i64::MIN` folds to a comparison,
    /// exactly like the `__nexa_div` runtime helper. For modulo, the
    /// quotient is computed first and `r = n - (n / c) * c` follows.
    fn gen_const_divmod(&mut self, op: BinaryOp, c: i64, span: Span, out: &mut String) {
        if c == 1 {
            if op == BinaryOp::Mod {
                out.push_str("    xor eax, eax\n");
            }
            return;
        }
        if c == -1 {
            if op == BinaryOp::Mod {
                out.push_str("    xor eax, eax\n");
                return;
            }
            let trap = self.label("div_overflow");
            let done = self.label("div_done");
            out.push_str("    mov rcx, 0x8000000000000000\n");
            out.push_str("    cmp rax, rcx\n");
            out.push_str(&format!("    je {trap}\n"));
            out.push_str("    neg rax\n");
            out.push_str(&format!("    jmp {done}\n"));
            out.push_str(&format!("{trap}:\n"));
            self.emit_runtime_error(out, ".Lerr_div_overflow", span);
            out.push_str(&format!("{done}:\n"));
            return;
        }
        if c == i64::MIN {
            // n / MIN is 1 only for n == MIN, else 0; n % MIN is 0 only
            // for n == MIN, else n.
            if op == BinaryOp::Div {
                out.push_str("    mov rcx, 0x8000000000000000\n");
                out.push_str("    cmp rax, rcx\n");
                out.push_str("    sete al\n    movzx rax, al\n");
            } else {
                out.push_str("    mov rcx, 0x8000000000000000\n");
                out.push_str("    xor edx, edx\n");
                out.push_str("    cmp rax, rcx\n");
                out.push_str("    cmove rax, rdx\n");
            }
            return;
        }
        let is_mod = op == BinaryOp::Mod;
        // For modulo, keep the dividend around: r = n - (n / c) * c.
        if is_mod {
            out.push_str("    push rax\n");
        }
        let ac = c.unsigned_abs();
        if ac.is_power_of_two() {
            let k = ac.trailing_zeros();
            out.push_str("    mov rcx, rax\n");
            out.push_str("    sar rcx, 63\n");
            out.push_str(&format!("    mov rdx, 0x{:x}\n", ac - 1));
            out.push_str("    and rcx, rdx\n");
            out.push_str("    add rax, rcx\n");
            out.push_str(&format!("    sar rax, {k}\n"));
            if c < 0 {
                out.push_str("    neg rax\n");
            }
        } else {
            let (magic, shift) = unsigned_div_magic(ac);
            out.push_str("    mov rcx, rax\n");
            out.push_str("    mov rdx, rax\n");
            out.push_str("    sar rdx, 63\n");
            out.push_str("    xor rax, rdx\n");
            out.push_str("    sub rax, rdx\n");
            out.push_str(&format!("    mov rbx, 0x{magic:x}\n"));
            out.push_str("    mul rbx\n");
            out.push_str(&format!("    shr rdx, {shift}\n"));
            let done = self.label("div_done");
            out.push_str("    test rcx, rcx\n");
            out.push_str(&format!("    jns {done}\n"));
            out.push_str("    neg rdx\n");
            out.push_str(&format!("{done}:\n"));
            out.push_str("    mov rax, rdx\n");
            if c < 0 {
                out.push_str("    neg rax\n");
            }
        }
        if is_mod {
            out.push_str(&format!("    mov rdx, 0x{:x}\n", c as u64));
            out.push_str("    imul rax, rdx\n");
            out.push_str("    pop rcx\n");
            out.push_str("    sub rcx, rax\n");
            out.push_str("    mov rax, rcx\n");
        }
    }

    /// Emit `cmp` for an integer/boolean comparison in its cheapest form
    /// (memory vs. immediate when one side is a variable and the other a
    /// constant) and return the effective operator after any operand flip.
    fn gen_int_cmp(
        &mut self,
        left: &Expr,
        op: BinaryOp,
        right: &Expr,
        depth: usize,
        out: &mut String,
    ) -> BinaryOp {
        if let Expr::Variable { name } = left {
            if let Some(ConstVal::Int(c)) = const_eval(right)
                .filter(|v| matches!(v, ConstVal::Int(c) if i32::try_from(*c).is_ok()))
            {
                let slot = self.binding(name.span);
                let loc = self.slot_location(slot);
                out.push_str(&format!(
                    "    cmp {}{}, {}\n",
                    self.size_prefix(slot),
                    loc,
                    c
                ));
                return op;
            }
        }
        if let Expr::Variable { name } = right {
            if let Some(ConstVal::Int(c)) = const_eval(left)
                .filter(|v| matches!(v, ConstVal::Int(c) if i32::try_from(*c).is_ok()))
            {
                let slot = self.binding(name.span);
                let loc = self.slot_location(slot);
                out.push_str(&format!(
                    "    cmp {}{}, {}\n",
                    self.size_prefix(slot),
                    loc,
                    c
                ));
                return flip_cmp_op(op);
            }
        }
        if let Expr::Variable { name } = left {
            let slot = self.binding(name.span);
            let loc = self.slot_location(slot);
            self.gen_expr(right, depth, out);
            out.push_str("    mov rbx, rax\n");
            out.push_str(&format!(
                "    cmp {}{}, rbx\n",
                self.size_prefix(slot),
                loc
            ));
            return op;
        }
        if let Expr::Variable { name } = right {
            let slot = self.binding(name.span);
            let loc = self.slot_location(slot);
            self.gen_expr(left, depth, out);
            out.push_str(&format!(
                "    cmp rax, {}{}\n",
                self.size_prefix(slot),
                loc
            ));
            return op;
        }
        let left_ty = self.gen_expr(left, depth, out);
        let temp = self.temp_offset(depth);
        store_temp(out, &left_ty, temp);
        self.gen_expr(right, depth + 1, out);
        out.push_str("    mov rbx, rax\n");
        out.push_str(&format!("    mov rax, [rbp - {}]\n", temp));
        out.push_str("    cmp rax, rbx\n");
        op
    }

    /// Emit a conditional jump to `label` when `expr` evaluates to
    /// `jump_when`. Integer comparisons jump directly off the flags
    /// instead of materializing a 0/1 in rax first.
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
                out.push_str(&format!("    jmp {}\n", label));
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
                    (BinaryOp::Equal, true) => "je",
                    (BinaryOp::Equal, false) => "jne",
                    (BinaryOp::NotEqual, true) => "jne",
                    (BinaryOp::NotEqual, false) => "je",
                    (BinaryOp::Less, true) => "jl",
                    (BinaryOp::Less, false) => "jge",
                    (BinaryOp::LessEq, true) => "jle",
                    (BinaryOp::LessEq, false) => "jg",
                    (BinaryOp::Greater, true) => "jg",
                    (BinaryOp::Greater, false) => "jle",
                    (BinaryOp::GreaterEq, true) => "jge",
                    (BinaryOp::GreaterEq, false) => "jl",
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
                out.push_str("    test rax, rax\n");
                out.push_str(&format!(
                    "    {} {}\n",
                    if jump_when { "jnz" } else { "jz" },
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

    fn print_static(&mut self, value: &str, out: &mut String) {
        let label = self.intern_string(value);
        out.push_str(&format!(
            "    lea rax, [rip + {}]\n    mov rcx, rax\n    call nexa_ui_print_str\n",
            label
        ));
    }

    /// Evaluate an expression and print its value with the runtime helper
    /// matching its type (a no-op in the windowed backend, which prints
    /// nothing to stdout). A float result is already in xmm0, the first
    /// float argument register; other values move to rcx.
    /// Print an enum value through the UI snapshot helpers
    /// (`Shape.Circle(2.0)`, `Screen.List`), branching on the tag.
    /// The value pointer is in `rax` on entry and restored on exit
    /// (pushed twice, so rsp stays 16-byte aligned for the calls);
    /// payloads print recursively (nested enums and structs too).
    /// An array payload cannot reach here (the analyzer rejects
    /// Text() of an array-carrying enum).
    fn print_ui_enum_value(&mut self, ty: &Type, out: &mut String) {
        let Type::Enum(name, args) = ty else {
            unreachable!("UI enum print of a non-enum type")
        };
        let name = name.clone();
        let def = self.analyzed.enums[&name].instantiated(args);
        out.push_str("    push rax\n    push rax\n");
        let done = self.label("ui_enum_done");
        for (tag, variant) in def.variants.iter().enumerate() {
            let next = self.label("ui_enum_next");
            out.push_str(&format!(
                "    mov rax, [rsp]\n    cmp qword ptr [rax], {}\n    jne {}\n",
                tag, next
            ));
            let head = if variant.payload.is_empty() {
                format!("{}.{}", name, variant.name)
            } else {
                format!("{}.{}(", name, variant.name)
            };
            let head_label = self.intern_string(&head);
            out.push_str(&format!(
                "    lea rax, [rip + {}]\n    mov rcx, rax\n    call nexa_ui_print_str\n",
                head_label
            ));
            for (i, payload_ty) in variant.payload.iter().enumerate() {
                if i > 0 {
                    self.print_static(", ", out);
                }
                out.push_str("    mov rax, [rsp]\n");
                if *payload_ty == Type::Float {
                    out.push_str(&format!("    movsd xmm0, [rax + {}]\n", 8 + 8 * i));
                    out.push_str("    call nexa_ui_print_float\n");
                } else {
                    out.push_str(&format!("    mov rax, [rax + {}]\n", 8 + 8 * i));
                    self.print_ui_payload_value(payload_ty, out);
                }
            }
            if !variant.payload.is_empty() {
                self.print_static(")", out);
            }
            out.push_str(&format!("    jmp {}\n{}:\n", done, next));
        }
        out.push_str(&format!("{}:\n    pop rax\n    pop rax\n", done));
    }

    /// Print one payload/field word (in `rax`, Float handled by the
    /// caller) through the UI snapshot helpers.
    fn print_ui_payload_value(&mut self, ty: &Type, out: &mut String) {
        match ty {
            Type::String => {
                out.push_str("    mov rcx, rax\n    call nexa_ui_print_str\n")
            }
            Type::Bool => {
                out.push_str("    mov rcx, rax\n    call nexa_ui_print_bool\n")
            }
            Type::Enum(_, _) => self.print_ui_enum_value(ty, out),
            Type::Struct(name) => {
                let def = self.analyzed.structs[name].clone();
                out.push_str("    push rax\n    push rax\n");
                self.print_static(&format!("{}{{", name), out);
                for (i, (field, field_ty)) in def.fields.iter().enumerate() {
                    if i > 0 {
                        self.print_static(", ", out);
                    }
                    self.print_static(&format!("{}: ", field), out);
                    out.push_str("    mov rax, [rsp]\n");
                    if *field_ty == Type::Float {
                        out.push_str(&format!("    movsd xmm0, [rax + {}]\n", 8 * i));
                        out.push_str("    call nexa_ui_print_float\n");
                    } else {
                        out.push_str(&format!("    mov rax, [rax + {}]\n", 8 * i));
                        self.print_ui_payload_value(field_ty, out);
                    }
                }
                self.print_static("}", out);
                out.push_str("    pop rax\n    pop rax\n");
            }
            _ => out.push_str("    mov rcx, rax\n    call nexa_ui_print_int\n"),
        }
    }

    /// Evaluate an expression and print its value with the runtime helper
    /// matching its type (a no-op in the windowed backend, which prints
    /// nothing to stdout).
    /// Append one enum value (pointer in `rax`, restored on exit) to
    /// the piecewise Text buffer: `Shape.Circle(2.0)`, recursively
    /// for nested enum/struct payloads. The pointer is pushed twice
    /// so rsp stays 16-byte aligned for the calls.
    fn text_ui_enum_value(&mut self, ty: &Type, out: &mut String) {
        let Type::Enum(name, args) = ty else {
            unreachable!("UI enum text of a non-enum type")
        };
        let name = name.clone();
        let def = self.analyzed.enums[&name].instantiated(args);
        out.push_str("    push rax\n    push rax\n");
        let done = self.label("ui_text_enum_done");
        for (tag, variant) in def.variants.iter().enumerate() {
            let next = self.label("ui_text_enum_next");
            out.push_str(&format!(
                "    mov rax, [rsp]\n    cmp qword ptr [rax], {}\n    jne {}\n",
                tag, next
            ));
            let head = if variant.payload.is_empty() {
                format!("{}.{}", name, variant.name)
            } else {
                format!("{}.{}(", name, variant.name)
            };
            let head_label = self.intern_string(&head);
            out.push_str(&format!(
                "    lea rcx, [rip + {}]\n    call nexa_ui_text_append_str\n",
                head_label
            ));
            for (i, payload_ty) in variant.payload.iter().enumerate() {
                if i > 0 {
                    let sep = self.intern_string(", ");
                    out.push_str(&format!(
                        "    lea rcx, [rip + {}]\n    call nexa_ui_text_append_str\n",
                        sep
                    ));
                }
                out.push_str("    mov rax, [rsp]\n");
                if *payload_ty == Type::Float {
                    out.push_str(&format!("    movsd xmm0, [rax + {}]\n", 8 + 8 * i));
                    out.push_str("    call nexa_ui_text_append_float\n");
                } else {
                    out.push_str(&format!("    mov rax, [rax + {}]\n", 8 + 8 * i));
                    self.text_ui_payload_value(payload_ty, out);
                }
            }
            if !variant.payload.is_empty() {
                let close = self.intern_string(")");
                out.push_str(&format!(
                    "    lea rcx, [rip + {}]\n    call nexa_ui_text_append_str\n",
                    close
                ));
            }
            out.push_str(&format!("    jmp {}\n{}:\n", done, next));
        }
        out.push_str(&format!("{}:\n    pop rax\n    pop rax\n", done));
    }

    /// Append one payload/field word (in `rax`, Float handled by the
    /// caller) to the piecewise Text buffer.
    fn text_ui_payload_value(&mut self, ty: &Type, out: &mut String) {
        match ty {
            Type::String => {
                out.push_str("    mov rcx, rax\n    call nexa_ui_text_append_str\n")
            }
            Type::Bool => {
                out.push_str("    mov rcx, rax\n    call nexa_ui_text_append_bool\n")
            }
            Type::Enum(_, _) => self.text_ui_enum_value(ty, out),
            Type::Struct(name) => {
                let def = self.analyzed.structs[name].clone();
                out.push_str("    push rax\n    push rax\n");
                let open = self.intern_string(&format!("{}{{", name));
                out.push_str(&format!(
                    "    lea rcx, [rip + {}]\n    call nexa_ui_text_append_str\n",
                    open
                ));
                for (i, (field, field_ty)) in def.fields.iter().enumerate() {
                    if i > 0 {
                        let sep = self.intern_string(", ");
                        out.push_str(&format!(
                            "    lea rcx, [rip + {}]\n    call nexa_ui_text_append_str\n",
                            sep
                        ));
                    }
                    let field_label = self.intern_string(&format!("{}: ", field));
                    out.push_str(&format!(
                        "    lea rcx, [rip + {}]\n    call nexa_ui_text_append_str\n",
                        field_label
                    ));
                    out.push_str("    mov rax, [rsp]\n");
                    if *field_ty == Type::Float {
                        out.push_str(&format!("    movsd xmm0, [rax + {}]\n", 8 * i));
                        out.push_str("    call nexa_ui_text_append_float\n");
                    } else {
                        out.push_str(&format!("    mov rax, [rax + {}]\n", 8 * i));
                        self.text_ui_payload_value(field_ty, out);
                    }
                }
                let close = self.intern_string("}");
                out.push_str(&format!(
                    "    lea rcx, [rip + {}]\n    call nexa_ui_text_append_str\n",
                    close
                ));
                out.push_str("    pop rax\n    pop rax\n");
            }
            _ => out.push_str("    mov rcx, rax\n    call nexa_ui_text_append_int\n"),
        }
    }

    fn print_expr_value(&mut self, expr: &Expr, out: &mut String) {
        let ty = self.gen_expr(expr, 0, out);
        match &ty {
            Type::Float => out.push_str("    call nexa_ui_print_float\n"),
            Type::String => {
                out.push_str("    mov rcx, rax\n    call nexa_ui_print_str\n")
            }
            Type::Bool => {
                out.push_str("    mov rcx, rax\n    call nexa_ui_print_bool\n")
            }
            Type::Enum(_, _) => {
                let enum_ty = ty.clone();
                self.print_ui_enum_value(&enum_ty, out);
                if self.owned_heap_type(expr).is_some() {
                    // A fresh construction (or an action's return
                    // value) rendered directly is a temporary:
                    // release it after printing, or every render
                    // leaks one block.
                    out.push_str("    mov rcx, rax\n");
                    self.emit_release_rcx(&enum_ty, out);
                }
            }
            _ => out.push_str("    mov rcx, rax\n    call nexa_ui_print_int\n"),
        }
    }

    fn print_indent(&mut self, depth: usize, out: &mut String) {
        out.push_str(&format!(
            "    mov ecx, {}\n    call nexa_ui_indent\n",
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
                "    lea {}, [rip + __nexa_ui_handler_{}]\n",
                reg, index
            )),
            None => out.push_str(&format!("    xor {}, {}\n", reg, reg)),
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
                // temp: the taken arm loads its payload bindings out
                // of it. Bindings are retained into their own slots
                // (store_replacing_raw), so the arm body may reassign
                // the matched variable or mutate the container the
                // target came from without dangling. An owned target
                // (a fresh construction, an action's return value) is
                // released in the taken arm, after the bindings are
                // retained and before the body runs — so a `return`
                // in the body cannot skip it, and the bindings'
                // references keep the payloads alive. At the arm's
                // end the bindings are released and zeroed; the
                // function exit releases them again (a no-op after
                // zeroing) on a `return` path. The analyzer proved
                // the arms exhaustive, so falling through the tag
                // chain can only reach the wildcard arm (or nothing).
                let target_ty = self.gen_expr(target, depth, out);
                let target_temp = self.temp_offset(depth);
                out.push_str(&format!("    mov [rbp - {}], rax\n", target_temp));
                out.push_str("    mov rax, [rax]\n");
                let owned_ty = self.owned_heap_type(target);
                let enum_name = match &target_ty {
                    Type::Enum(name, args) => (name.clone(), args.clone()),
                    _ => unreachable!("match target is an enum (semantics)"),
                };
                let (enum_name, type_args) = enum_name;
                let def = self.analyzed.enums[&enum_name].instantiated(&type_args);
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
                                "    cmp rax, {}\n    je {}\n",
                                tag, lbl
                            ));
                            arm_labels.push(Some(lbl));
                        }
                        Pattern::Wildcard { .. } => {
                            arm_labels.push(Some(self.label("match_arm")));
                        }
                    }
                }
                // Falling through the chain reaches the wildcard arm
                // (always last) when there is one; without one the
                // arms are exhaustive and this jump is unreachable.
                let fallthrough = arms
                    .iter()
                    .zip(arm_labels.iter())
                    .find(|(arm, _)| matches!(arm.pattern, Pattern::Wildcard { .. }))
                    .and_then(|(_, lbl)| lbl.clone())
                    .unwrap_or_else(|| end.clone());
                out.push_str(&format!("    jmp {}\n", fallthrough));
                for (arm, lbl) in arms.iter().zip(arm_labels.iter()) {
                    if let Some(lbl) = lbl {
                        out.push_str(&format!("{}:\n", lbl));
                    }
                    let mut binding_slots: Vec<(usize, Type)> = Vec::new();
                    if let Pattern::Variant { name, bindings, .. } = &arm.pattern {
                        let payload = def
                            .payload_of(&name.name)
                            .expect("the analyzer checked the variant exists")
                            .to_vec();
                        for (i, (binding, payload_ty)) in
                            bindings.iter().zip(payload.iter()).enumerate()
                        {
                            if binding.name == "_" {
                                continue;
                            }
                            let slot = self.binding(binding.span);
                            out.push_str(&format!(
                                "    mov rax, [rbp - {}]\n",
                                target_temp
                            ));
                            if *payload_ty == Type::Float {
                                out.push_str(&format!(
                                    "    movsd xmm0, [rax + {}]\n",
                                    8 + 8 * i
                                ));
                            } else {
                                out.push_str(&format!(
                                    "    mov rax, [rax + {}]\n",
                                    8 + 8 * i
                                ));
                            }
                            self.store_replacing_raw(payload_ty, slot, out);
                            binding_slots.push((slot, payload_ty.clone()));
                        }
                    }
                    if let Some(owned_ty) = &owned_ty {
                        out.push_str(&format!(
                            "    mov rcx, [rbp - {}]\n",
                            target_temp
                        ));
                        self.emit_release_rcx(owned_ty, out);
                    }
                    for stmt in &arm.body.statements {
                        self.gen_stmt(stmt, depth, out);
                    }
                    for (slot, payload_ty) in &binding_slots {
                        if payload_ty.is_heap() {
                            let loc = self.slot_location(*slot);
                            out.push_str(&format!("    mov rcx, {}\n", loc));
                            self.emit_release_rcx(payload_ty, out);
                            // Zero the slot so the function-exit
                            // release is a null no-op (and a loop's
                            // next match rebinds from null).
                            if let Some(reg) = self.slot_reg(*slot) {
                                out.push_str(&format!("    xor {}, {}\n", reg, reg));
                            } else if self.is_state_slot(*slot) {
                                out.push_str(&format!(
                                    "    mov qword ptr [rip + __nexa_ui_state + {}], 0\n",
                                    slot * 8
                                ));
                            } else {
                                out.push_str(&format!(
                                    "    mov qword ptr [rbp - {}], 0\n",
                                    self.offset(*slot)
                                ));
                            }
                        }
                    }
                    out.push_str(&format!("    jmp {}\n", end));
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
                    out.push_str(&format!("    jmp {}\n{}:\n", end_lbl, else_lbl));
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
                out.push_str(&format!("    jmp {}\n{}:\n", start, end));
            }
            Stmt::Repeat { count, body, span } => {
                let start = self.label("repeat_start");
                let next = self.label("repeat_next");
                let end = self.label("repeat_end");
                let slot = self.analyzed.repeat_counters[span];
                let off = self.offset(slot);
                self.gen_expr(count, depth, out);
                out.push_str(&format!("    mov [rbp - {}], rax\n", off));
                out.push_str(&format!("{}:\n", start));
                out.push_str(&format!("    mov rax, [rbp - {}]\n", off));
                out.push_str("    test rax, rax\n");
                out.push_str(&format!("    jle {}\n", end));
                // `continue` still counts the iteration down.
                self.loop_stack.push((next.clone(), end.clone()));
                for s in &body.statements {
                    self.gen_stmt(s, depth, out);
                }
                self.loop_stack.pop();
                out.push_str(&format!("{}:\n", next));
                out.push_str(&format!("    sub qword ptr [rbp - {}], 1\n", off));
                out.push_str(&format!("    jmp {}\n{}:\n", start, end));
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
                out.push_str("    xor eax, eax\n");
                self.store_slot(out, &Type::Int, loop_slots.counter);
                let start = self.label("for_start");
                let next = self.label("for_next");
                let end = self.label("for_end");
                out.push_str(&format!("{}:\n", start));
                out.push_str(&format!(
                    "    mov rax, {}\n",
                    self.slot_location(loop_slots.counter)
                ));
                out.push_str(&format!(
                    "    mov rbx, {}\n",
                    self.slot_location(loop_slots.array)
                ));
                out.push_str("    cmp rax, [rbx - 24]\n");
                out.push_str(&format!("    jae {}\n", end));
                if elem_ty == Type::Float {
                    out.push_str("    movsd xmm0, [rbx + rax * 8]\n");
                } else {
                    out.push_str("    mov rax, [rbx + rax * 8]\n");
                }
                // The element is borrowed from the array: retain it
                // into the item slot, releasing the previous
                // iteration's element.
                self.store_replacing_raw(&elem_ty, item_slot, out);
                if let Some(index) = index {
                    out.push_str(&format!(
                        "    mov rax, {}\n",
                        self.slot_location(loop_slots.counter)
                    ));
                    self.store_slot(out, &Type::Int, self.binding(index.span));
                }
                self.loop_stack.push((next.clone(), end.clone()));
                for s in &body.statements {
                    self.gen_stmt(s, depth, out);
                }
                self.loop_stack.pop();
                out.push_str(&format!("{}:\n", next));
                out.push_str(&format!(
                    "    add {}{}, 1\n",
                    self.size_prefix(loop_slots.counter),
                    self.slot_location(loop_slots.counter)
                ));
                out.push_str(&format!("    jmp {}\n{}:\n", start, end));
            }
            Stmt::Break { .. } => {
                let (_, end) = self
                    .loop_stack
                    .last()
                    .expect("break inside a loop (semantics)");
                out.push_str(&format!("    jmp {}\n", end));
            }
            Stmt::Continue { .. } => {
                let (next, _) = self
                    .loop_stack
                    .last()
                    .expect("continue inside a loop (semantics)");
                out.push_str(&format!("    jmp {}\n", next));
            }
            Stmt::Expr(expr) => {
                let ty = self.gen_expr(expr, depth, out);
                if let Some(owned_ty) = self.owned_heap_type(expr) {
                    debug_assert_eq!(ty, owned_ty);
                    out.push_str("    mov rcx, rax\n");
                    self.emit_release_rcx(&owned_ty, out);
                }
            }
            Stmt::Return { value, .. } => {
                // The value is already in rax (or xmm0 for Float); jump to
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
                        self.spill_float_regs(out);
                        out.push_str("    mov rcx, rax\n    call __nexa_retain\n");
                        self.reload_float_regs(out);
                    }
                }
                if let Some(label) = &self.return_label {
                    out.push_str(&format!("    jmp {}\n", label));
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
                Literal::Int(v) => out.push_str(&format!("    mov rax, {}\n", v)),
                Literal::Bool(v) => {
                    out.push_str(&format!("    mov rax, {}\n", if *v { 1 } else { 0 }))
                }
                Literal::Str(s) => {
                    let label = self.label("str");
                    self.strings.push((label.clone(), s.clone()));
                    out.push_str(&format!("    lea rax, [rip + {}]\n", label));
                }
                Literal::Float(v) => {
                    let label = self.label("float");
                    self.floats.push((label.clone(), v.to_bits()));
                    out.push_str(&format!("    movsd xmm0, [rip + {}]\n", label));
                }
            },
            Expr::Variable { name } => {
                let slot = self.binding(name.span);
                if self.is_state_slot(slot) {
                    if result_ty == Type::Float {
                        out.push_str(&format!(
                            "    movsd xmm0, [rip + __nexa_ui_state + {}]\n",
                            slot * 8
                        ));
                    } else {
                        out.push_str(&format!(
                            "    mov rax, [rip + __nexa_ui_state + {}]\n",
                            slot * 8
                        ));
                    }
                } else if let Some(reg) = self.slot_reg(slot) {
                    if result_ty == Type::Float {
                        out.push_str(&format!("    movsd xmm0, {}\n", reg));
                    } else {
                        out.push_str(&format!("    mov rax, {}\n", reg));
                    }
                } else {
                    let off = self.offset(slot);
                    load_rax(out, &result_ty, off);
                }
            }
            Expr::Unary { op, expr, .. } => {
                let ty = self.gen_expr(expr, depth, out);
                match op {
                    UnaryOp::Negate if ty == Type::Float => {
                        out.push_str(
                            "    movsd xmm1, [rip + .LC_sign_mask]\n    xorpd xmm0, xmm1\n",
                        );
                    }
                    UnaryOp::Negate => {
                        out.push_str("    neg rax\n");
                        self.emit_overflow_trap(out, expr.span());
                    }
                    UnaryOp::Not => {
                        out.push_str("    test rax, rax\n    sete al\n    movzx rax, al\n")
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
                    out.push_str("    test rax, rax\n");
                    out.push_str(&format!(
                        "    {} {}\n",
                        if *op == BinaryOp::And { "jz" } else { "jnz" },
                        short
                    ));
                    self.gen_expr(right, depth, out);
                    out.push_str(&format!(
                        "    jmp {}\n{}:\n    mov rax, {}\n{}:\n",
                        end,
                        short,
                        if *op == BinaryOp::And { 0 } else { 1 },
                        end
                    ));
                    return Type::Bool;
                }

                // Integer/boolean comparisons use the peephole path:
                // no operand is materialized when a cheaper `cmp` exists.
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
                        BinaryOp::Equal => "sete",
                        BinaryOp::NotEqual => "setne",
                        BinaryOp::Less => "setl",
                        BinaryOp::LessEq => "setle",
                        BinaryOp::Greater => "setg",
                        BinaryOp::GreaterEq => "setge",
                        _ => unreachable!(),
                    };
                    out.push_str(&format!("    {} al\n    movzx rax, al\n", set));
                    return result_ty;
                }

                // Division/modulo by a constant divisor: strength-reduce
                // to a multiply/shift sequence instead of `idiv`. The
                // divisor expression is pure when it folds to a constant,
                // so it is never evaluated. A zero divisor keeps the
                // generic path, which traps at runtime.
                if left_ty_static == Type::Int
                    && matches!(op, BinaryOp::Div | BinaryOp::Mod)
                {
                    if let Some(ConstVal::Int(c)) = const_eval(right) {
                        if c != 0 {
                            self.gen_expr(left, depth, out);
                            self.gen_const_divmod(*op, c, expr.span(), out);
                            return result_ty;
                        }
                    }
                }

                let left_ty = self.gen_expr(left, depth, out);
                let temp = self.temp_offset(depth);
                store_temp(out, &left_ty, temp);
                self.gen_expr(right, depth + 1, out);
                if left_ty == Type::Float {
                    out.push_str("    movsd xmm1, xmm0\n");
                    out.push_str(&format!("    movsd xmm0, [rbp - {}]\n", temp));
                } else {
                    out.push_str("    mov rbx, rax\n");
                    out.push_str(&format!("    mov rax, [rbp - {}]\n", temp));
                }

                if left_ty == Type::String {
                    // Operands that are owned heap strings (a
                    // concatenation, or a value loaded out of a fresh
                    // container) are temporaries: the
                    // comparison/concatenation has read them, so they are
                    // released now. The left operand still sits in its
                    // temp slot; the right one is in rbx (callee-saved,
                    // preserved by the helper call). The result in rax is
                    // saved across the releases.
                    let left_owns = self.owned_heap_type(left).is_some();
                    let right_owns = self.owned_heap_type(right).is_some();
                    match op {
                        BinaryOp::Add => {
                            self.spill_float_regs(out);
                            out.push_str("    mov rcx, rax\n    mov rdx, rbx\n");
                            self.load_err_loc(out, expr.span());
                            out.push_str("    call __nexa_concat\n");
                            self.reload_float_regs(out);
                        }
                        BinaryOp::Equal | BinaryOp::NotEqual => {
                            self.spill_float_regs(out);
                            out.push_str(
                                "    mov rcx, rax\n    mov rdx, rbx\n    call __nexa_str_eq\n",
                            );
                            self.reload_float_regs(out);
                        }
                        _ => unreachable!("string ordering rejected by semantics"),
                    }
                    if left_owns || right_owns {
                        // Save the result above the shadow space; the
                        // release helper tail-calls free, whose shadow
                        // space would overwrite a pushed value.
                        out.push_str("    sub rsp, 40\n    mov [rsp + 32], rax\n");
                        self.spill_float_regs(out);
                        if left_owns {
                            out.push_str(&format!(
                                "    mov rcx, [rbp - {}]\n    call __nexa_release\n",
                                temp
                            ));
                        }
                        if right_owns {
                            out.push_str("    mov rcx, rbx\n    call __nexa_release\n");
                        }
                        self.reload_float_regs(out);
                        out.push_str("    mov rax, [rsp + 32]\n    add rsp, 40\n");
                    }
                    if *op == BinaryOp::NotEqual {
                        out.push_str("    xor eax, 1\n");
                    }
                    return result_ty;
                }

                if matches!(left_ty, Type::Struct(_)) {
                    // Struct equality is field-wise (see
                    // __nexa_struct_eq_<Name>). The left operand is in
                    // rax (its temp slot) and the right one in rbx;
                    // owned struct literals are released after the call.
                    let name = match &left_ty {
                        Type::Struct(n) => n.clone(),
                        _ => unreachable!(),
                    };
                    let left_owns = self.owned_heap_type(left).is_some();
                    let right_owns = self.owned_heap_type(right).is_some();
                    out.push_str(&format!(
                        "    mov rcx, rax\n    mov rdx, rbx\n    call __nexa_struct_eq_{}\n",
                        name
                    ));
                    if left_owns || right_owns {
                        // Stash the result in 48 bytes of stack (32 for
                        // the shadow space, 16 for the result, so the
                        // stack stays aligned for the release calls)
                        // instead of push/pop.
                        out.push_str("    sub rsp, 48\n    mov [rsp + 32], rax\n");
                        if left_owns {
                            out.push_str(&format!(
                                "    mov rcx, [rbp - {}]\n    call __nexa_release_{}\n",
                                temp, name
                            ));
                        }
                        if right_owns {
                            out.push_str(&format!(
                                "    mov rcx, rbx\n    call __nexa_release_{}\n",
                                name
                            ));
                        }
                        out.push_str("    mov rax, [rsp + 32]\n    add rsp, 48\n");
                    }
                    if *op == BinaryOp::NotEqual {
                        out.push_str("    xor eax, 1\n");
                    }
                    return result_ty;
                }

                if matches!(left_ty, Type::Enum(_, _)) {
                    // Enum equality is tag + payload (see
                    // __nexa_enum_eq_<Name>_<argc>), never by pointer:
                    // two values of the same variant with equal
                    // payloads compare equal however they were
                    // produced. Left is in rax (its temp slot), right
                    // in rbx; owned operands are released after.
                    let left_owns = self.owned_heap_type(left).is_some();
                    let right_owns = self.owned_heap_type(right).is_some();
                    self.spill_float_regs(out);
                    out.push_str(&format!(
                        "    mov rcx, rax\n    mov rdx, rbx\n    call {}\n",
                        Self::enum_eq_label(&left_ty)
                    ));
                    self.reload_float_regs(out);
                    if left_owns || right_owns {
                        out.push_str("    sub rsp, 16\n    mov [rsp], rax\n");
                        if left_owns {
                            out.push_str(&format!("    mov rcx, [rbp - {}]\n", temp));
                            self.emit_release_rcx(&left_ty, out);
                        }
                        if right_owns {
                            out.push_str("    mov rcx, rbx\n");
                            self.emit_release_rcx(&left_ty, out);
                        }
                        out.push_str("    mov rax, [rsp]\n    add rsp, 16\n");
                    }
                    if *op == BinaryOp::NotEqual {
                        out.push_str("    xor eax, 1\n");
                    }
                    return result_ty;
                }

                if left_ty == Type::Float {
                    match op {
                        BinaryOp::Add => out.push_str("    addsd xmm0, xmm1\n"),
                        BinaryOp::Sub => out.push_str("    subsd xmm0, xmm1\n"),
                        BinaryOp::Mul => out.push_str("    mulsd xmm0, xmm1\n"),
                        BinaryOp::Div => out.push_str("    divsd xmm0, xmm1\n"),
                        BinaryOp::Mod => {
                            // fmod is provided by libm; keep the call ABI aligned.
                            self.spill_float_regs(out);
                            out.push_str("    call fmod\n");
                            self.reload_float_regs(out);
                        }
                        _ => {
                            let false_lbl = self.label("cmp_false");
                            let end = self.label("cmp_end");
                            out.push_str("    ucomisd xmm0, xmm1\n");
                            out.push_str(&format!("    jp {}\n", false_lbl));
                            let set = match op {
                                BinaryOp::Equal => "sete",
                                BinaryOp::NotEqual => "setne",
                                BinaryOp::Less => "setb",
                                BinaryOp::LessEq => "setbe",
                                BinaryOp::Greater => "seta",
                                BinaryOp::GreaterEq => "setae",
                                _ => unreachable!(),
                            };
                            out.push_str(&format!("    {} al\n    movzx rax, al\n    jmp {}\n{}:\n    xor eax, eax\n{}:\n", set, end, false_lbl, end));
                        }
                    }
                    return result_ty;
                }

                match op {
                    BinaryOp::Add => {
                        out.push_str("    add rax, rbx\n");
                        self.emit_overflow_trap(out, expr.span());
                    }
                    BinaryOp::Sub => {
                        out.push_str("    sub rax, rbx\n");
                        self.emit_overflow_trap(out, expr.span());
                    }
                    BinaryOp::Mul => {
                        out.push_str("    imul rax, rbx\n");
                        self.emit_overflow_trap(out, expr.span());
                    }
                    BinaryOp::Div => {
                        self.spill_float_regs(out);
                        out.push_str("    mov rcx, rax\n    mov rdx, rbx\n");
                        self.load_err_loc(out, expr.span());
                        out.push_str("    call __nexa_div\n");
                        self.reload_float_regs(out);
                    }
                    BinaryOp::Mod => {
                        self.spill_float_regs(out);
                        out.push_str("    mov rcx, rax\n    mov rdx, rbx\n");
                        self.load_err_loc(out, expr.span());
                        out.push_str("    call __nexa_mod\n");
                        self.reload_float_regs(out);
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
                    out.push_str("    test rax, rax\n");
                    out.push_str(&format!("    jnz {}\n", ok));
                    self.emit_runtime_error(out, ".Lerr_assert", *span);
                    out.push_str(&format!("{}:\n", ok));
                    out.push_str("    xor eax, eax\n");
                    return Type::Void;
                }

                if callee.name == "print" {
                    let ty = self.gen_expr(&args[0], depth, out);
                    self.spill_float_regs(out);
                    match ty {
                        Type::Float => out.push_str("    call __nexa_print_float\n"),
                        Type::String => {
                            if self.owned_heap_type(&args[0]).is_some() {
                                // An owned string printed directly is a
                                // temporary: print borrows it, then it is
                                // released.
                                out.push_str(
                                    "    sub rsp, 40\n    mov [rsp + 32], rax\n    mov rcx, rax\n    call __nexa_print_string\n    mov rcx, [rsp + 32]\n    call __nexa_release\n    add rsp, 40\n",
                                );
                            } else {
                                out.push_str("    mov rcx, rax\n    call __nexa_print_string\n")
                            }
                        }
                        Type::Bool => {
                            out.push_str("    mov rcx, rax\n    call __nexa_print_bool\n")
                        }
                        Type::Struct(name) => {
                            // The helper prints with no trailing newline;
                            // the call site adds it with putchar('\n'). A
                            // struct literal printed directly is a
                            // temporary: print borrows it, then it is
                            // released. The pointer is stashed in 48 bytes
                            // of stack (32 for the shadow space, 16 for
                            // the pointer, so the stack stays aligned for
                            // the calls) instead of push/pop.
                            if self.owned_heap_type(&args[0]).is_some() {
                                out.push_str(&format!(
                                    "    sub rsp, 48\n    mov [rsp + 32], rax\n    mov rcx, rax\n    call __nexa_print_{}\n    mov ecx, 10\n    call putchar\n    mov rcx, [rsp + 32]\n    add rsp, 48\n    call __nexa_release_{}\n",
                                    name, name
                                ));
                            } else {
                                out.push_str(&format!(
                                    "    mov rcx, rax\n    call __nexa_print_{}\n    mov ecx, 10\n    call putchar\n",
                                    name
                                ));
                            }
                        }
                        Type::Enum(_, _) => {
                            // Like a struct: the helper prints with no
                            // trailing newline and the call site adds
                            // it; an owned temporary is released after.
                            let enum_ty = ty.clone();
                            if self.owned_heap_type(&args[0]).is_some() {
                                out.push_str(&format!(
                                    "    sub rsp, 16\n    mov [rsp], rax\n    mov rcx, rax\n    call {}\n    mov ecx, 10\n    call putchar\n    mov rcx, [rsp]\n    add rsp, 16\n    call {}\n",
                                    Self::enum_print_label(&enum_ty),
                                    Self::release_label(&enum_ty).unwrap()
                                ));
                            } else {
                                out.push_str(&format!(
                                    "    mov rcx, rax\n    call {}\n    mov ecx, 10\n    call putchar\n",
                                    Self::enum_print_label(&enum_ty)
                                ));
                            }
                        }
                        _ => out.push_str("    mov rcx, rax\n    call __nexa_print_int\n"),
                    }
                    self.reload_float_regs(out);
                    out.push_str("    xor eax, eax\n");
                    return Type::Void;
                }

                if callee.name == "len" {
                    // Arrays keep their length in the header at -24; strings
                    // are NUL-terminated, so their length comes from strlen.
                    let arg_ty = self.gen_expr(&args[0], depth, out);
                    match arg_ty {
                        Type::String => {
                            self.spill_float_regs(out);
                            if self.owned_heap_type(&args[0]).is_some() {
                                // A fresh string temporary: measure it,
                                // then release it (pointer and length are
                                // stashed above the 32-byte shadow space).
                                out.push_str("    sub rsp, 48\n    mov [rsp + 32], rax\n");
                                out.push_str("    mov rcx, rax\n    call strlen\n");
                                out.push_str("    mov [rsp + 40], rax\n");
                                out.push_str("    mov rcx, [rsp + 32]\n");
                                self.emit_release_rcx(&arg_ty, out);
                                out.push_str("    mov rax, [rsp + 40]\n    add rsp, 48\n");
                            } else {
                                out.push_str("    mov rcx, rax\n    call strlen\n");
                            }
                            self.reload_float_regs(out);
                        }
                        _ => {
                            if self.owned_heap_type(&args[0]).is_some() {
                                // A fresh array literal: read its length,
                                // then release it (it is a temporary). The
                                // pointer and length are stashed in 48
                                // bytes of stack (32 for the shadow space
                                // the release call needs, 16 for the stash,
                                // so the stack stays aligned for it)
                                // instead of push/pop.
                                out.push_str("    sub rsp, 48\n    mov [rsp + 32], rax\n");
                                out.push_str("    mov rax, [rax - 24]\n");
                                out.push_str("    mov [rsp + 40], rax\n");
                                out.push_str("    mov rcx, [rsp + 32]\n");
                                self.emit_release_rcx(&arg_ty, out);
                                out.push_str("    mov rax, [rsp + 40]\n    add rsp, 48\n");
                            } else {
                                out.push_str("    mov rax, [rax - 24]\n");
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
                        self.spill_float_regs(out);
                        out.push_str("    mov rcx, rax\n    call __nexa_retain\n");
                        self.reload_float_regs(out);
                    }
                    self.spill_float_regs(out);
                    out.push_str(&format!("    mov rcx, [rbp - {}]\n", arr_temp));
                    if value_ty == Type::Float {
                        out.push_str("    movq rdx, xmm0\n");
                    } else {
                        out.push_str("    mov rdx, rax\n");
                    }
                    self.load_err_loc(out, *span);
                    out.push_str(&format!(
                        "    call __nexa_append_array_{}\n",
                        Self::type_mangle(&elem_ty)
                    ));
                    self.reload_float_regs(out);
                    self.store_slot(out, &arr_ty, slot);
                    out.push_str("    xor eax, eax\n");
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
                    out.push_str(&format!("    mov rax, [rbp - {}]\n", index_temp));
                    out.push_str("    test rax, rax\n");
                    out.push_str(&format!("    js {}\n", bounds));
                    out.push_str(&format!("    mov rbx, [rbp - {}]\n", arr_temp));
                    out.push_str("    cmp rax, [rbx - 24]\n");
                    out.push_str(&format!("    jae {}\n", bounds));
                    if Self::release_label(&elem_ty).is_some() {
                        out.push_str("    mov rcx, [rbx + rax * 8]\n");
                        self.emit_release_rcx(&elem_ty, out);
                        // The release call may clobber rax; reload the
                        // index and the array pointer from their temps.
                        out.push_str(&format!("    mov rax, [rbp - {}]\n", index_temp));
                        out.push_str(&format!("    mov rbx, [rbp - {}]\n", arr_temp));
                    }
                    self.spill_float_regs(out);
                    out.push_str("    mov r8, [rbx - 24]\n");
                    out.push_str("    sub r8, rax\n");
                    out.push_str("    dec r8\n");
                    out.push_str("    shl r8, 3\n");
                    out.push_str("    lea rcx, [rbx + rax * 8]\n");
                    out.push_str("    lea rdx, [rbx + rax * 8 + 8]\n");
                    out.push_str("    call memmove\n");
                    self.reload_float_regs(out);
                    out.push_str("    dec qword ptr [rbx - 24]\n");
                    out.push_str("    xor eax, eax\n");
                    out.push_str(&format!("    jmp {}\n", done));
                    out.push_str(&format!("{}:\n", bounds));
                    self.emit_runtime_error(out, ".Lerr_index", *span);
                    out.push_str(&format!("{}:\n", done));
                    return Type::Void;
                }

                if callee.name == "save_text" || callee.name == "load_text" || callee.name == "split" || callee.name == "now" || callee.name == "today" || callee.name == "format_datetime" || callee.name == "json_escape" || callee.name == "json_has" || callee.name == "json_get_string" || callee.name == "json_get_int" || callee.name == "json_get_float" || callee.name == "json_get_bool" || callee.name == "http_get" || callee.name == "http_post" || callee.name == "http_get_headers" || callee.name == "http_post_headers" || callee.name == "http_status" || callee.name == "substring" || callee.name == "char_at" || callee.name == "to_string" || callee.name == "parse_int" || callee.name == "parse_float" || callee.name == "args" || callee.name == "exit" || callee.name == "eprint" {
                    // File builtins (src/file_runtime.c, linked into
                    // every program). Arguments are borrowed (rcx, rdx;
                    // the frame reserves the 32-byte shadow space);
                    // owned temporaries are released after the call.
                    // load_text/split return a fresh owned heap value.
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
                        out.push_str(&format!("    mov rcx, [rbp - {}]\n", temps[0]));
                    }
                    if temps.len() > 1 {
                        out.push_str(&format!("    mov rdx, [rbp - {}]\n", temps[1]));
                    }
                    if temps.len() > 2 {
                        out.push_str(&format!("    mov r8, [rbp - {}]\n", temps[2]));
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
                    out.push_str(&format!("    call {}\n", symbol));
                    self.reload_float_regs(out);
                    let owned: Vec<(usize, Type)> = args
                        .iter()
                        .enumerate()
                        .filter_map(|(i, a)| {
                            self.owned_heap_type(a).map(|ty| (temps[i], ty))
                        })
                        .collect();
                    if !owned.is_empty() {
                        // Preserve the result across the releases: stash
                        // it above the 32-byte shadow space in 48 bytes
                        // of stack (32 shadow + 16 stash, so the stack
                        // stays 16-byte aligned for the release calls)
                        // instead of push/pop.
                        out.push_str("    sub rsp, 48\n    mov [rsp + 32], rax\n");
                        for (temp, ty) in owned {
                            out.push_str(&format!("    mov rcx, [rbp - {}]\n", temp));
                            self.emit_release_rcx(&ty, out);
                        }
                        out.push_str("    mov rax, [rsp + 32]\n    add rsp, 48\n");
                    }
                    return match callee.name.as_str() {
                        "save_text" | "exit" | "eprint" => {
                            out.push_str("    xor eax, eax\n");
                            Type::Void
                        }
                        "load_text" | "today" | "format_datetime" | "json_escape" | "json_get_string" | "http_get" | "http_post" | "http_get_headers" | "http_post_headers" | "substring" | "char_at" | "to_string" => Type::String,
                        "now" | "json_get_int" | "http_status" | "parse_int" => Type::Int,
                        "json_has" | "json_get_bool" => Type::Bool,
                        "json_get_float" | "parse_float" => {
                            // The runtime returns the double's bits in
                            // rax; move them to the float register.
                            out.push_str("    movq xmm0, rax\n");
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
                // value (a concatenation, a struct literal) is transferred
                // to the callee, which releases it at exit. Spill the
                // float registers first: the retain calls may clobber them.
                self.spill_float_regs(out);
                for (i, (arg, ty)) in args.iter().zip(sig.params.iter()).enumerate() {
                    if ty.is_heap()
                        && self.owned_heap_type(arg).is_none()
                    {
                        let temp = self.temp_offset(depth + i);
                        out.push_str(&format!(
                            "    mov rax, [rbp - {}]\n    mov rcx, rax\n    call __nexa_retain\n",
                            temp
                        ));
                    }
                }
                // Windows passes four integer arguments (rcx, rdx,
                // r8, r9) and four float arguments (xmm0-xmm3); the rest
                // go on the stack at [rsp + 32 + 8*i], above the 32-byte
                // shadow space the frame reserves at [rsp].
                let int_regs = ["rcx", "rdx", "r8", "r9"];
                let float_regs = ["xmm0", "xmm1", "xmm2", "xmm3"];
                let mut int_i = 0;
                let mut float_i = 0;
                let mut stack_i = 0;
                for (i, ty) in sig.params.iter().enumerate() {
                    let temp = self.temp_offset(depth + i);
                    match ty {
                        Type::Float => {
                            if float_i < 4 {
                                out.push_str(&format!(
                                    "    movsd {}, [rbp - {}]\n",
                                    float_regs[float_i], temp
                                ));
                                float_i += 1;
                            } else {
                                out.push_str(&format!("    mov rax, [rbp - {}]\n", temp));
                                out.push_str(&format!(
                                    "    mov [rsp + {}], rax\n",
                                    32 + stack_i * 8
                                ));
                                stack_i += 1;
                            }
                        }
                        _ => {
                            if int_i < 4 {
                                out.push_str(&format!(
                                    "    mov {}, [rbp - {}]\n",
                                    int_regs[int_i], temp
                                ));
                                int_i += 1;
                            } else {
                                out.push_str(&format!("    mov rax, [rbp - {}]\n", temp));
                                out.push_str(&format!(
                                    "    mov [rsp + {}], rax\n",
                                    32 + stack_i * 8
                                ));
                                stack_i += 1;
                            }
                        }
                    }
                }
                out.push_str(&format!(
                    "    call {}\n",
                    Self::action_label(&callee.name, overloads.len(), target)
                ));
                self.reload_float_regs(out);
                // A void action leaves nothing in rax; a valued action
                // leaves its result in rax (or xmm0 for Float), so only
                // zero it for void calls.
                if sig.ret == Type::Void {
                    out.push_str("    xor eax, eax\n");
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
                self.spill_float_regs(out);
                out.push_str(&format!(
                    "    mov ecx, {}\n    call __nexa_alloc_struct\n",
                    size
                ));
                self.reload_float_regs(out);
                let temp = self.temp_offset(depth);
                out.push_str(&format!("    mov [rbp - {}], rax\n", temp));
                for (i, (_, value)) in fields.iter().enumerate() {
                    let field_ty = self.gen_expr(value, depth + 1, out);
                    if field_ty.is_heap()
                        && self.owned_heap_type(value).is_none()
                    {
                        self.spill_float_regs(out);
                        out.push_str(
                            "    push rax\n    mov rcx, rax\n    call __nexa_retain\n    pop rax\n",
                        );
                        self.reload_float_regs(out);
                    }
                    out.push_str(&format!("    mov rbx, [rbp - {}]\n", temp));
                    let off = 8 + 8 * i;
                    if field_ty == Type::Float {
                        out.push_str(&format!("    movsd [rbx + {}], xmm0\n", off));
                    } else {
                        out.push_str(&format!("    mov [rbx + {}], rax\n", off));
                    }
                }
                out.push_str(&format!("    mov rax, [rbp - {}]\n    add rax, 8\n", temp));
            }
            Expr::EnumLit { args, .. } => {
                // A payload-less variant is its immortal singleton
                // (the value points at the tag, label + 8). A
                // payload-carrying variant allocates a fixed-size
                // block `[refcount][tag][payload...]` (sized by the
                // widest variant), like a struct literal: the block
                // pointer sits in a temp at depth while the payload
                // values are evaluated at depth + 1, a borrowed heap
                // payload is retained, and the value is block + 8
                // (pointing at the tag).
                let (enum_name, variant) = self
                    .enum_value_of(expr)
                    .expect("EnumLit is an enum value");
                let def = self.analyzed.enums[&enum_name].clone();
                let tag = def
                    .variants
                    .iter()
                    .position(|v| v.name == variant)
                    .expect("the analyzer checked the variant exists");
                if def.variants[tag].payload.is_empty() {
                    out.push_str(&format!(
                        "    lea rax, [rip + {} + 8]\n",
                        Self::enum_singleton_label(&result_ty, &variant)
                    ));
                } else {
                    let size = 8 + 8 * (1 + def.max_payload());
                    self.spill_float_regs(out);
                    out.push_str(&format!(
                        "    mov ecx, {}\n    call __nexa_alloc_struct\n",
                        size
                    ));
                    self.reload_float_regs(out);
                    let temp = self.temp_offset(depth);
                    out.push_str(&format!("    mov [rbp - {}], rax\n", temp));
                    out.push_str(&format!(
                        "    mov qword ptr [rax + 8], {}\n",
                        tag
                    ));
                    for (i, arg) in args.iter().enumerate() {
                        let arg_ty = self.gen_expr(arg, depth + 1, out);
                        if arg_ty.is_heap() && self.owned_heap_type(arg).is_none() {
                            self.spill_float_regs(out);
                            out.push_str(
                                "    push rax\n    mov rcx, rax\n    call __nexa_retain\n    pop rax\n",
                            );
                            self.reload_float_regs(out);
                        }
                        out.push_str(&format!("    mov rbx, [rbp - {}]\n", temp));
                        let off = 16 + 8 * i;
                        if arg_ty == Type::Float {
                            out.push_str(&format!("    movsd [rbx + {}], xmm0\n", off));
                        } else {
                            out.push_str(&format!("    mov [rbx + {}], rax\n", off));
                        }
                    }
                    out.push_str(&format!(
                        "    mov rax, [rbp - {}]\n    add rax, 8\n",
                        temp
                    ));
                }
            }
            Expr::Field { base, field, .. } => {
                if let Some((_, variant)) = self.enum_value_of(expr) {
                    out.push_str(&format!(
                        "    lea rax, [rip + {} + 8]\n",
                        Self::enum_singleton_label(&result_ty, &variant)
                    ));
                    return result_ty;
                }
                let base_ty = self.gen_expr(base, depth, out);
                let (field_index, field_ty) = self.field_info(&base_ty, &field.name);
                let off = 8 * field_index;
                if self.owned_heap_type(base).is_some() {
                    // The base is a fresh struct literal: load the field,
                    // then release the base (it is a temporary). The base
                    // pointer is kept in rbx, and the field value is saved
                    // in a temp across the release call, so the stack stays
                    // aligned for it. A heap field whose only owner is the
                    // base is retained first, so the base release cannot
                    // free the value being loaded.
                    out.push_str("    mov rbx, rax\n");
                    let temp = self.temp_offset(depth);
                    if field_ty == Type::Float {
                        out.push_str(&format!("    movsd xmm0, [rbx + {}]\n", off));
                        out.push_str(&format!("    movsd [rbp - {}], xmm0\n", temp));
                        out.push_str("    mov rcx, rbx\n");
                        self.emit_release_rcx(&base_ty, out);
                        out.push_str(&format!("    movsd xmm0, [rbp - {}]\n", temp));
                    } else {
                        out.push_str(&format!("    mov rax, [rbx + {}]\n", off));
                        out.push_str(&format!("    mov [rbp - {}], rax\n", temp));
                        if field_ty.is_heap() {
                            self.spill_float_regs(out);
                            out.push_str("    mov rcx, rax\n    call __nexa_retain\n");
                            self.reload_float_regs(out);
                        }
                        out.push_str("    mov rcx, rbx\n");
                        self.emit_release_rcx(&base_ty, out);
                        out.push_str(&format!("    mov rax, [rbp - {}]\n", temp));
                    }
                } else if field_ty == Type::Float {
                    out.push_str(&format!("    movsd xmm0, [rax + {}]\n", off));
                } else {
                    out.push_str(&format!("    mov rax, [rax + {}]\n", off));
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
                self.spill_float_regs(out);
                out.push_str(&format!("    mov ecx, {}\n    call malloc\n", 24 + n * 8));
                self.reload_float_regs(out);
                out.push_str(&format!("    mov qword ptr [rax], {}\n", n));
                out.push_str(&format!("    mov qword ptr [rax + 8], {}\n", n));
                out.push_str("    mov qword ptr [rax + 16], 1\n");
                for i in 0..n {
                    let temp = self.temp_offset(depth + i);
                    if elem_ty == Type::Float {
                        out.push_str(&format!(
                            "    movsd xmm0, [rbp - {}]\n    movsd [rax + {}], xmm0\n",
                            temp,
                            24 + i * 8
                        ));
                    } else {
                        // A borrowed heap element (a variable, a field,
                        // an element) gains a second owner in the array:
                        // retain it. A fresh heap value is transferred
                        // as-is. The block pointer lives in rax, so it is
                        // pushed across the retain call (`__nexa_retain`
                        // is a leaf that makes no calls, so the push is
                        // safe here, as in the struct-literal field
                        // retain above).
                        if elem_ty.is_heap()
                            && self.owned_heap_type(&elements[i]).is_none()
                        {
                            self.spill_float_regs(out);
                            out.push_str(&format!(
                                "    push rax\n    mov rcx, [rbp - {}]\n    call __nexa_retain\n    pop rax\n",
                                temp
                            ));
                            self.reload_float_regs(out);
                        }
                        out.push_str(&format!(
                            "    mov rbx, [rbp - {}]\n    mov [rax + {}], rbx\n",
                            temp,
                            24 + i * 8
                        ));
                    }
                }
                out.push_str("    lea rax, [rax + 24]\n");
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
                out.push_str(&format!("    mov rax, [rbp - {}]\n", index_temp));
                out.push_str("    test rax, rax\n");
                out.push_str(&format!("    js {}\n", bounds));
                out.push_str(&format!("    mov rbx, [rbp - {}]\n", base_temp));
                out.push_str("    cmp rax, [rbx - 24]\n");
                out.push_str(&format!("    jae {}\n", bounds));
                if elem_ty == Type::Float {
                    out.push_str("    movsd xmm0, [rbx + rax * 8]\n");
                } else {
                    out.push_str("    mov rax, [rbx + rax * 8]\n");
                }
                if self.owned_heap_type(base).is_some() {
                    // The base is a fresh array literal: the element is
                    // loaded, then the base is released (it is a
                    // temporary). The element is saved in the index temp
                    // across the release call, mirroring the Field arm's
                    // owned-base handling. A heap element whose only
                    // owner is the base is retained first, so the base
                    // release cannot free the value being loaded.
                    if elem_ty == Type::Float {
                        out.push_str(&format!("    movsd [rbp - {}], xmm0\n", index_temp));
                        out.push_str("    mov rcx, rbx\n");
                        self.emit_release_rcx(&base_ty, out);
                        out.push_str(&format!("    movsd xmm0, [rbp - {}]\n", index_temp));
                    } else {
                        out.push_str(&format!("    mov [rbp - {}], rax\n", index_temp));
                        if elem_ty.is_heap() {
                            self.spill_float_regs(out);
                            out.push_str("    mov rcx, rax\n    call __nexa_retain\n");
                            self.reload_float_regs(out);
                        }
                        out.push_str("    mov rcx, rbx\n");
                        self.emit_release_rcx(&base_ty, out);
                        out.push_str(&format!("    mov rax, [rbp - {}]\n", index_temp));
                    }
                }
                out.push_str(&format!("    jmp {}\n", done));
                out.push_str(&format!("{}:\n", bounds));
                self.emit_runtime_error(out, ".Lerr_index", expr.span());
                out.push_str(&format!("{}:\n", done));
            }
        }
        result_ty
    }
}

use crate::span::Span;

fn store_rax(out: &mut String, ty: &Type, off: usize) {
    if *ty == Type::Float {
        out.push_str(&format!("    movsd [rbp - {}], xmm0\n", off));
    } else {
        out.push_str(&format!("    mov [rbp - {}], rax\n", off));
    }
}

fn load_rax(out: &mut String, ty: &Type, off: usize) {
    if *ty == Type::Float {
        out.push_str(&format!("    movsd xmm0, [rbp - {}]\n", off));
    } else {
        out.push_str(&format!("    mov rax, [rbp - {}]\n", off));
    }
}

fn store_temp(out: &mut String, ty: &Type, off: usize) {
    if *ty == Type::Float {
        out.push_str(&format!("    movsd [rbp - {}], xmm0\n", off));
    } else {
        out.push_str(&format!("    mov [rbp - {}], rax\n", off));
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

fn runtime_asm() -> &'static str {
    r#"
.globl __nexa_runtime_error
__nexa_runtime_error:
    // rcx = message, rdx = location prefix ("file:line:col: "), both
    // NUL-terminated. Prints "<location><message>" to stderr (fd 2) via
    // the MinGW CRT, then exit(1). Never returns, so it aligns its own
    // stack (callers trap from whatever alignment they happen to be at,
    // including an action entry with no frame yet) and preserves
    // nothing. The 48 bytes are the 32-byte shadow space plus slots
    // for the two pointers above it.
    and rsp, -16
    sub rsp, 48
    mov [rsp + 32], rcx
    mov [rsp + 40], rdx
    mov rcx, rdx
    call strlen
    mov r8, rax
    mov rdx, [rsp + 40]
    mov ecx, 2
    call write
    mov rcx, [rsp + 32]
    call strlen
    mov r8, rax
    mov rdx, [rsp + 32]
    mov ecx, 2
    call write
    mov ecx, 1
    call exit

.globl __nexa_div
__nexa_div:
    // rcx = dividend, rdx = divisor, r8 = error location.
    // Returns the quotient in rax.
    test rdx, rdx
    jz .Ldiv_zero
    mov rax, -1
    cmp rdx, rax
    jne .Ldiv_ok
    mov rax, 0x8000000000000000
    cmp rcx, rax
    je .Ldiv_overflow
.Ldiv_ok:
    mov rax, rcx
    cqo
    idiv rdx
    ret
.Ldiv_zero:
    mov rdx, r8
    lea rcx, [rip + .Lerr_div_zero]
    call __nexa_runtime_error
.Ldiv_overflow:
    mov rdx, r8
    lea rcx, [rip + .Lerr_div_overflow]
    call __nexa_runtime_error

.globl __nexa_mod
__nexa_mod:
    // rcx = dividend, rdx = divisor, r8 = error location.
    // Returns the remainder in rax.
    test rdx, rdx
    jz .Lmod_zero
    mov rax, -1
    cmp rdx, rax
    jne .Lmod_ok
    mov rax, 0x8000000000000000
    cmp rcx, rax
    je .Lmod_overflow
.Lmod_ok:
    mov rax, rcx
    cqo
    idiv rdx
    mov rax, rdx
    ret
.Lmod_zero:
    mov rdx, r8
    lea rcx, [rip + .Lerr_div_zero]
    call __nexa_runtime_error
.Lmod_overflow:
    mov rdx, r8
    lea rcx, [rip + .Lerr_div_overflow]
    call __nexa_runtime_error


.globl __nexa_str_eq
__nexa_str_eq:
    // rcx = a, rdx = b. Returns 1 when the strings are equal, else 0.
    sub rsp, 40
    call strcmp
    add rsp, 40
    test eax, eax
    sete al
    movzx eax, al
    ret

.globl __nexa_concat
__nexa_concat:
    // rcx = a, rdx = b (data pointers; a 24-byte header holds len, cap,
    // refcount at -24, -16, -8), r8 = error location. Returns a fresh
    // string with spare capacity for future appends and a reference count
    // of 1; inputs are never mutated, so aliasing is safe. The frame
    // reserves 56 bytes: the 32-byte shadow space, a slot for the total
    // length at [rsp + 32], one for the capacity at [rsp + 40] (saved
    // across malloc, whose shadow-space use would overwrite pushed
    // values), and the error location at [rsp + 48].
    push rbp
    mov rbp, rsp
    push rbx
    push r12
    push r13
    push r14
    push r15
    sub rsp, 56
    mov [rsp + 48], r8
    mov r12, rcx
    mov r13, rdx
    mov r14, [r12 - 24]
    mov r15, [r13 - 24]
    mov rax, r14
    add rax, r15
    jo .Lconcat_overflow
    mov [rsp + 32], rax
    mov rcx, rax
    add rcx, rcx
    jo .Lconcat_overflow
    cmp rcx, 16
    jae .Lconcat_cap_ok
    mov rcx, 16
.Lconcat_cap_ok:
    mov [rsp + 40], rcx
    add rcx, 25
    jo .Lconcat_overflow
    call malloc
    test rax, rax
    jz .Lconcat_oom
    mov rbx, rax
    mov rcx, [rsp + 40]
    mov rax, [rsp + 32]
    mov [rbx], rax
    mov [rbx + 8], rcx
    mov qword ptr [rbx + 16], 1
    lea rcx, [rbx + 24]
    mov rdx, r12
    mov r8, r14
    call memcpy
    lea rcx, [rbx + r14 + 24]
    mov rdx, r13
    mov r8, r15
    call memcpy
    lea rax, [r14 + r15]
    mov byte ptr [rbx + rax + 24], 0
    lea rax, [rbx + 24]
    add rsp, 56
    pop r15
    pop r14
    pop r13
    pop r12
    pop rbx
    leave
    ret
.Lconcat_overflow:
    lea rcx, [rip + .Lerr_str_size]
    mov rdx, [rsp + 48]
    call __nexa_runtime_error
.Lconcat_oom:
    lea rcx, [rip + .Lerr_oom]
    mov rdx, [rsp + 48]
    call __nexa_runtime_error

.globl __nexa_retain
__nexa_retain:
    // Increments the reference count at [rcx - 8]. A count of 0 means the
    // string is immortal (a literal in .data) and is never counted.
    // Null-safe.
    test rcx, rcx
    jz .Lretain_done
    cmp qword ptr [rcx - 8], 0
    je .Lretain_done
    inc qword ptr [rcx - 8]
.Lretain_done:
    ret

.globl __nexa_release
__nexa_release:
    // Decrements the reference count at [rcx - 8]; when it reaches 0 the
    // 24-byte header and the data are freed. A count of 0 means the string
    // is immortal (a literal). Null-safe. This function saves no
    // registers, so it must TAIL-CALL free: a `call` would clobber the
    // return address and the following `ret` would loop forever.
    test rcx, rcx
    jz .Lrelease_done
    cmp qword ptr [rcx - 8], 0
    je .Lrelease_done
    dec qword ptr [rcx - 8]
    jnz .Lrelease_done
    lea rcx, [rcx - 24]
    jmp free
.Lrelease_done:
    ret

.globl __nexa_alloc_struct
__nexa_alloc_struct:
    // rcx = block size in bytes (8-byte refcount header + 8 per field).
    // Returns the block pointer; the refcount at [rax] is set to 1. The
    // struct value is the pointer to the first field (block + 8), so the
    // refcount of a struct value lives at [ptr - 8], like a string's.
    push rbp
    push rbx
    mov rbx, rcx
    sub rsp, 40
    mov rcx, rbx
    call malloc
    add rsp, 40
    mov qword ptr [rax], 1
    pop rbx
    pop rbp
    ret

.globl __nexa_str_append
__nexa_str_append:
    // rcx = address of the slot holding the string, rdx = string to
    // append, r8 = error location. Appends in place when the buffer is
    // uniquely owned and has room; otherwise allocates a fresh string
    // (via __nexa_concat) and stores it in the slot. The frame reserves
    // 56 bytes: the 32-byte shadow space, a slot for the fresh string
    // at [rsp + 32] (saved across the release, whose tail-called free
    // would overwrite a pushed value), and the error location at
    // [rsp + 48].
    push rbp
    mov rbp, rsp
    push rbx
    push r12
    push r13
    push r14
    push r15
    sub rsp, 56
    mov [rsp + 48], r8
    mov r12, rcx
    mov r13, rdx
    mov rbx, [r12]
    mov r14, [rbx - 24]
    mov rcx, [rbx - 16]
    mov rdx, [rbx - 8]
    mov r15, [r13 - 24]
    cmp rdx, 1
    jne .Lappend_fresh
    mov rax, r14
    add rax, r15
    jo .Lappend_overflow
    cmp rcx, rax
    jb .Lappend_fresh
    lea rcx, [rbx + r14]
    mov rdx, r13
    mov r8, r15
    call memcpy
    mov rax, r14
    add rax, r15
    mov byte ptr [rbx + rax], 0
    mov [rbx - 24], rax
    jmp .Lappend_done
.Lappend_fresh:
    mov rcx, rbx
    mov rdx, r13
    mov r8, [rsp + 48]
    call __nexa_concat
    mov [rsp + 32], rax
    mov rcx, rbx
    call __nexa_release
    mov rax, [rsp + 32]
    mov [r12], rax
.Lappend_done:
    add rsp, 56
    pop r15
    pop r14
    pop r13
    pop r12
    pop rbx
    leave
    ret
.Lappend_overflow:
    lea rcx, [rip + .Lerr_str_size]
    mov rdx, [rsp + 48]
    call __nexa_runtime_error

__nexa_print_int:
    // rcx = the integer. Prints it with printf("%ld\n").
    sub rsp, 40
    mov rdx, rcx
    lea rcx, [rip + .LC_fmt_int]
    call printf
    add rsp, 40
    ret

__nexa_format_float:
    // rcx = a 48-byte buffer, xmm0 = the double. Format it with
    // snprintf("%.17g") into the buffer, then append ".0" when the text
    // has no '.', exponent or nan/inf marker, so whole-valued floats
    // read as "4.0" not "4" (%.17g alone strips the decimal point).
    // The buffer is NUL-terminated. Used by __nexa_print_float and by
    // the per-struct print helpers for float fields.
    // A Windows variadic call takes a float argument in the XMM
    // register AND in the corresponding integer register (the MSVCRT
    // reads the vararg from the GPR), so for snprintf the double goes
    // in r9 (4th argument) as well as xmm3; xmm0 alone prints garbage.
    // The frame reserves the 32-byte shadow space snprintf needs; the
    // push leaves rsp aligned at the call.
    push rbx
    mov rbx, rcx
    sub rsp, 32
    mov rdx, 48
    lea r8, [rip + .LC_fmt_float_plain]
    movq r9, xmm0
    movapd xmm3, xmm0
    call snprintf
    add rsp, 32
    // eax = the length that would have been written (or negative on
    // failure). Leave the buffer as-is when truncated or on failure.
    cmp eax, 45
    ja .Lfmt_float_done
    // Scan buf[0..rax] for '.', 'e', 'E', 'n' (nan) or 'i' (inf).
    xor ecx, ecx
.Lfmt_float_scan:
    cmp rcx, rax
    jae .Lfmt_float_append
    movzx edx, byte ptr [rbx + rcx]
    cmp dl, '.'
    je .Lfmt_float_done
    cmp dl, 'e'
    je .Lfmt_float_done
    cmp dl, 'E'
    je .Lfmt_float_done
    cmp dl, 'n'
    je .Lfmt_float_done
    cmp dl, 'i'
    je .Lfmt_float_done
    inc rcx
    jmp .Lfmt_float_scan
.Lfmt_float_append:
    // No marker found: append ".0" and a NUL terminator.
    mov word ptr [rbx + rax], 0x302e
    mov byte ptr [rbx + rax + 2], 0
.Lfmt_float_done:
    pop rbx
    ret

__nexa_print_float:
    // xmm0 = the double. Format it, then print with a newline.
    // The frame reserves 88 bytes: the 32-byte shadow space, a 48-byte
    // buffer at [rsp + 32], and 8 bytes of padding to keep the stack
    // 16-byte aligned at the calls.
    sub rsp, 88
    lea rcx, [rsp + 32]
    call __nexa_format_float
    lea rcx, [rsp + 32]
    call puts
    add rsp, 88
    ret

__nexa_print_string:
    // rcx = the string. Tail-call puts, like the Linux backend.
    jmp puts

__nexa_print_bool:
    // rcx = the boolean. Prints "true" or "false" with puts.
    test rcx, rcx
    jz .Lprint_false
    lea rcx, [rip + .LC_bool_true]
    jmp puts
.Lprint_false:
    lea rcx, [rip + .LC_bool_false]
    jmp puts

.section .rodata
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
.text
"#
}

/// A compile-time constant value, for constant folding.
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
fn flip_cmp_op(op: BinaryOp) -> BinaryOp {
    match op {
        BinaryOp::Less => BinaryOp::Greater,
        BinaryOp::LessEq => BinaryOp::GreaterEq,
        BinaryOp::Greater => BinaryOp::Less,
        BinaryOp::GreaterEq => BinaryOp::LessEq,
        other => other,
    }
}

/// Magic number for unsigned division by a constant `d`: returns
/// `(magic, shift)` such that for every `u64` `n`,
/// `n / d == ((magic as u128 * n as u128) >> 64) as u64 >> shift`.
/// Requires `d >= 2` and `d` not a power of two (powers of two use
/// shifts). This is the Granlund-Montgomery "round up" magic: with
/// `s = floor(log2 d)`, `magic = floor(2^(64+s) / d) + 1` fits in 64 bits
/// (for non-powers of two the quotient is never an integer, so the `+ 1`
/// is exactly the ceiling) and the formula is exact for all `n`.
fn unsigned_div_magic(d: u64) -> (u64, u32) {
    debug_assert!(d >= 2 && !d.is_power_of_two());
    let s = 63 - d.leading_zeros();
    let m = ((1u128 << (64 + s)) / d as u128 + 1) as u64;
    (m, s)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Reference implementation of the signed constant-division sequence
    /// emitted by `gen_const_divmod`, for tests: `n / d` with `d != 0`.
    fn magic_div_i64(n: i64, d: i64) -> i64 {
        assert_ne!(d, 0);
        if d == 1 {
            return n;
        }
        if d == -1 {
            assert_ne!(n, i64::MIN);
            return -n;
        }
        if d == i64::MIN {
            return if n == i64::MIN { 1 } else { 0 };
        }
        let ad = d.unsigned_abs();
        let q = if ad.is_power_of_two() {
            let k = ad.trailing_zeros();
            let bias = if n < 0 { (ad - 1) as i64 } else { 0 };
            n.wrapping_add(bias) >> k
        } else {
            let (m, s) = unsigned_div_magic(ad);
            let a = n.unsigned_abs();
            let q_u = (((m as u128 * a as u128) >> 64) as u64) >> s;
            if n < 0 {
                -(q_u as i64)
            } else {
                q_u as i64
            }
        };
        if d < 0 {
            -q
        } else {
            q
        }
    }

    #[test]
    fn magic_division_matches_native_division() {
        let divisors: Vec<i64> = (2..=100)
            .chain([127, 255, 256, 1000, 12345, 1 << 20, 1 << 31, (1 << 62) - 1, i64::MAX])
            .chain((2..=100).map(|d| -d))
            .chain([-1, 1, i64::MIN])
            .collect();
        let mut dividends: Vec<i64> = vec![
            i64::MIN,
            i64::MIN + 1,
            -1_000_000,
            -999,
            -100,
            -7,
            -1,
            0,
            1,
            7,
            100,
            999,
            1_000_000,
            i64::MAX - 1,
            i64::MAX,
        ];
        // A deterministic spread across the whole range.
        let mut x: u64 = 0x9E3779B97F4A7C15;
        for _ in 0..2000 {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            dividends.push(x as i64);
        }
        for &d in &divisors {
            for &n in &dividends {
                if d == -1 && n == i64::MIN {
                    continue; // Overflows; the emitter traps instead.
                }
                assert_eq!(magic_div_i64(n, d), n / d, "n={}, d={}", n, d);
                // Modulo follows from the quotient: n % d == n - (n / d) * d.
                assert_eq!(
                    n - magic_div_i64(n, d) * d,
                    n % d,
                    "n={}, d={}",
                    n, d
                );
            }
        }
    }
}
