use crate::diagnostics::Diagnostic;
use crate::span::Span;
use crate::syntax::ast::*;
use crate::types::Type;
use std::collections::{HashMap, HashSet};

/// Type information produced by semantic analysis and consumed by the native
/// backend. Spans identify AST nodes; binding ids are stable across scopes.
#[derive(Debug, Clone)]
pub struct AnalyzedProgram {
    pub program: Program,
    pub expr_types: HashMap<Span, Type>,
    pub bindings: HashMap<Span, usize>,
    pub slot_types: Vec<Type>,
    pub repeat_counters: HashMap<Span, usize>,
    /// One signature per overload of each action name, in definition order.
    pub actions: HashMap<String, Vec<ActionSignature>>,
    /// Which overload each call site resolved to (call span -> overload index).
    pub call_targets: HashMap<Span, usize>,
    /// Slots of `state` variables declared inside an `app` block. The
    /// native backend stores these in a global state array instead of the
    /// stack frame, so handlers and the render function can share them.
    pub state_slots: HashSet<usize>,
    /// Struct declarations, by name, in declaration order of their fields.
    /// The native backend uses this to lay out struct values and to emit
    /// a release helper per struct type.
    pub structs: HashMap<String, StructDef>,
}

/// A struct declaration's resolved fields: (field name, field type).
#[derive(Debug, Clone)]
pub struct StructDef {
    pub fields: Vec<(String, Type)>,
    pub span: Span,
}

#[derive(Debug, Clone)]
pub struct ActionSignature {
    pub params: Vec<Type>,
    pub ret: Type,
}

#[derive(Clone)]
struct Variable {
    ty: Type,
    mutable: bool,
    slot: usize,
}

pub struct SemanticAnalyzer {
    file_name: String,
    scopes: Vec<HashMap<String, Variable>>,
    actions: HashMap<String, Vec<ActionSignature>>,
    call_targets: HashMap<Span, usize>,
    /// How many definitions of each action name the main pass has already
    /// analyzed — the overload index of the next definition, in order.
    action_seen: HashMap<String, usize>,
    analyzed: Option<AnalyzedProgram>,
    state_slots: HashSet<usize>,
    /// Struct declarations, by name. Resolved before inference, so a
    /// struct literal's type and a field access's type are known while
    /// inferring action parameters.
    structs: HashMap<String, StructDef>,
}

impl SemanticAnalyzer {
    pub fn new(file_name: impl Into<String>) -> Self {
        Self {
            file_name: file_name.into(),
            scopes: vec![HashMap::new()],
            actions: HashMap::new(),
            call_targets: HashMap::new(),
            action_seen: HashMap::new(),
            analyzed: None,
            state_slots: HashSet::new(),
            structs: HashMap::new(),
        }
    }

    /// Compatibility entry point: validate without retaining the typed result.
    pub fn analyze(&mut self, program: &Program) -> Result<(), Diagnostic> {
        self.analyze_program(program).map(|_| ())
    }

    pub fn analyze_program(&mut self, program: &Program) -> Result<AnalyzedProgram, Diagnostic> {
        self.scopes.clear();
        self.scopes.push(HashMap::new());
        self.actions.clear();
        self.action_seen.clear();
        self.state_slots.clear();
        self.structs.clear();

        // A UI application is the whole program (spec section 7), apart from
        // action and struct declarations — which is how an imported helper
        // file shares code with a UI program, and how its handlers call
        // overloaded helpers. Ordinary top-level statements cannot be mixed
        // with an app.
        if let Some((app_index, _)) = program
            .statements
            .iter()
            .enumerate()
            .find(|(_, s)| matches!(s, Stmt::UiApp { .. }))
        {
            for (i, stmt) in program.statements.iter().enumerate() {
                if i != app_index
                    && !matches!(stmt, Stmt::Action { .. } | Stmt::StructDecl { .. })
                {
                    self.set_source_file(program, i);
                    return Err(self.error(
                        stmt.span(),
                        "A UI program can only contain the app and action declarations.",
                        Some("Move ordinary statements inside an event handler, or write a separate non-UI program.".into()),
                    ));
                }
            }
        }

        // Struct declarations are resolved before inference: a struct
        // literal's type and a field access's type must be known while
        // inferring action parameters. Field types are resolved after all
        // names are collected, so a struct may refer to one declared
        // later in the program.
        self.resolve_structs(program)?;

        let mut declarations = Vec::new();
        for (i, stmt) in program.statements.iter().enumerate() {
            self.set_source_file(program, i);
            if let Stmt::Action { name, params, .. } = stmt {
                if name.name == "print" || name.name == "assert" {
                    return Err(self.error(
                        name.span,
                        format!("The name '{}' is reserved.", name.name),
                        Some("Choose another action name.".into()),
                    ));
                }
                // Same name, different overload: allowed. The overloads are
                // told apart by their inferred parameter types, in
                // definition order.
                let mut names = Vec::new();
                for param in params {
                    if names.contains(&param.name) {
                        return Err(self.error(
                            param.span,
                            format!("Duplicate parameter '{}'.", param.name),
                            None,
                        ));
                    }
                    names.push(param.name.clone());
                }
                declarations.push((name, params.as_slice(), stmt));
            }
        }

        let signatures = self.infer_actions(&declarations, program)?;
        self.actions = signatures;

        let analyzed = AnalyzedProgram {
            program: program.clone(),
            expr_types: HashMap::new(),
            bindings: HashMap::new(),
            slot_types: Vec::new(),
            repeat_counters: HashMap::new(),
            actions: self.actions.clone(),
            call_targets: self.call_targets.clone(),
            state_slots: HashSet::new(),
            structs: self.structs.clone(),
        };
        self.analyzed = Some(analyzed);

        for (i, stmt) in program.statements.iter().enumerate() {
            self.set_source_file(program, i);
            self.analyze_stmt(stmt)?;
        }

        let mut analyzed = self.analyzed.take().unwrap();
        analyzed.state_slots = self.state_slots.clone();
        Ok(analyzed)
    }

    /// Point diagnostics at the file a top-level statement came from (the
    /// module loader records one per statement; a program parsed from a
    /// single source repeats that file, so this is a no-op there).
    fn set_source_file(&mut self, program: &Program, index: usize) {
        if let Some(file) = program.sources.get(index) {
            self.file_name = file.clone();
        }
    }

    /// Collect the top-level struct declarations and resolve their field
    /// types. Names are collected first, so a struct may refer to one
    /// declared later; a field type that names no known type is an error.
    fn resolve_structs(&mut self, program: &Program) -> Result<(), Diagnostic> {
        let mut decls: Vec<(&Ident, &[StructField], Span)> = Vec::new();
        for (i, stmt) in program.statements.iter().enumerate() {
            if let Stmt::StructDecl {
                name, fields, span,
            } = stmt
            {
                self.set_source_file(program, i);
                if self.structs.contains_key(&name.name) || decls.iter().any(|(n, _, _)| n.name == name.name) {
                    return Err(self.error(
                        name.span,
                        format!("Struct '{}' is already declared.", name.name),
                        Some("Choose another struct name.".into()),
                    ));
                }
                let mut seen = Vec::new();
                for field in fields {
                    if seen.contains(&field.name.name) {
                        return Err(self.error(
                            field.name.span,
                            format!(
                                "Struct '{}' has two fields named '{}'.",
                                name.name, field.name.name
                            ),
                            None,
                        ));
                    }
                    seen.push(field.name.name.clone());
                }
                decls.push((name, fields.as_slice(), *span));
            }
        }
        // Register the names first so field types may refer forward.
        for (name, _, span) in &decls {
            self.structs.insert(
                name.name.clone(),
                StructDef {
                    fields: Vec::new(),
                    span: *span,
                },
            );
        }
        for (name, fields, _) in &decls {
            let mut resolved = Vec::new();
            for field in fields.iter() {
                let ty = self.resolve_type_name(&field.ty_name)?;
                resolved.push((field.name.name.clone(), ty));
            }
            self.structs.get_mut(&name.name).unwrap().fields = resolved;
        }
        Ok(())
    }

    /// A field type name: `Int`, `Float`, `String`, `Bool`, or a struct
    /// name declared in this program.
    fn resolve_type_name(&self, ty_name: &Ident) -> Result<Type, Diagnostic> {
        match ty_name.name.as_str() {
            "Int" => Ok(Type::Int),
            "Float" => Ok(Type::Float),
            "String" => Ok(Type::String),
            "Bool" => Ok(Type::Bool),
            other => {
                if self.structs.contains_key(other) {
                    Ok(Type::Struct(other.to_string()))
                } else {
                    Err(self.error(
                        ty_name.span,
                        format!("Unknown type '{}'.", other),
                        Some("Use Int, Float, String, Bool, or a declared struct name.".into()),
                    ))
                }
            }
        }
    }

    /// The fields of a struct type, if the type is a struct.
    fn struct_fields(&self, ty: &Type) -> Option<&Vec<(String, Type)>> {
        match ty {
            Type::Struct(name) => self.structs.get(name).map(|d| &d.fields),
            _ => None,
        }
    }

    fn infer_actions(
        &mut self,
        declarations: &[(&Ident, &[Ident], &Stmt)],
        program: &Program,
    ) -> Result<HashMap<String, Vec<ActionSignature>>, Diagnostic> {
        let mut solver = Inference::default();
        let top_scope = infer_top_scope(program, &self.structs);

        // Group the definitions by name, in definition order: each one is
        // an overload, and its parameters get their own solver entries.
        let mut overload_index: HashMap<String, usize> = HashMap::new();
        let mut overload_decls: Vec<(&str, usize, &[Ident], &Stmt)> = Vec::new();
        let mut resolver = OverloadResolver {
            overloads: HashMap::new(),
            resolved: HashMap::new(),
            calls: Vec::new(),
            error: None,
        };
        for (name, params, stmt) in declarations {
            let oi = *overload_index.entry(name.name.clone()).or_insert(0);
            overload_index.insert(name.name.clone(), oi + 1);
            let mut param_ids = Vec::new();
            for (index, _) in params.iter().enumerate() {
                solver.add_param(&name.name, oi, index);
                param_ids.push(
                    solver.ids[&(name.name.clone(), oi, index)],
                );
            }
            resolver
                .overloads
                .entry(name.name.clone())
                .or_default()
                .push(param_ids);
            overload_decls.push((&name.name, oi, params, stmt));
        }

        // Walk passes: each pass walks every overload body and the top
        // level, resolving call sites as their argument types become known.
        // A pass that resolves nothing new means the fixpoint is reached.
        loop {
            let resolved_before = resolver.resolved.len();
            for (name, oi, params, stmt) in &overload_decls {
                if let Stmt::Action { body, .. } = stmt {
                    let mut ctx = InferCtx {
                        action: name,
                        overload: *oi,
                        params,
                        scope: top_scope.clone(),
                        solver: &mut solver,
                        resolver: &mut resolver,
                        structs: &self.structs,
                    };
                    for statement in &body.statements {
                        ctx.walk_stmt(statement);
                    }
                }
            }
            for stmt in &program.statements {
                if !matches!(stmt, Stmt::Action { .. }) {
                    let mut ctx = InferCtx {
                        action: "__top",
                        overload: 0,
                        params: &[],
                        scope: top_scope.clone(),
                        solver: &mut solver,
                        resolver: &mut resolver,
                        structs: &self.structs,
                    };
                    ctx.walk_stmt(stmt);
                }
            }
            if resolver.error.is_some() || resolver.resolved.len() == resolved_before {
                break;
            }
        }
        if let Some(err) = resolver.error.take() {
            return Err(err);
        }
        for (span, callee, _) in &resolver.calls {
            if !resolver.resolved.contains_key(span) {
                return Err(Diagnostic::error(
                    "Semantic Error",
                    "<inference>",
                    *span,
                    format!(
                        "Cannot determine which overload of '{}' to call: several overloads match, and nothing pins the argument types.",
                        callee
                    ),
                    Some("Make the overloads' parameter types differ, or pass arguments of a known type.".into()),
                ));
            }
        }

        solver.solve()?;

        // Two overloads of one name with identical parameter types can
        // never be told apart, so they are an error. This also keeps the
        // old "duplicate action" rejection for identical definitions,
        // including across imported files.
        let mut seen: HashMap<String, Vec<Vec<Type>>> = HashMap::new();
        for (name, oi, params, stmt) in &overload_decls {
            let types: Vec<Type> = params
                .iter()
                .enumerate()
                .map(|(i, _)| solver.param_type(name, *oi, i))
                .collect();
            let prev = seen.entry(name.to_string()).or_default();
            if prev.iter().any(|t| *t == types) {
                let file = program
                    .statements
                    .iter()
                    .position(|s| std::ptr::eq(s, *stmt))
                    .and_then(|i| program.sources.get(i))
                    .cloned()
                    .unwrap_or_else(|| "<inference>".to_string());
                return Err(Diagnostic::error(
                    "Semantic Error",
                    &file,
                    stmt.span(),
                    format!(
                        "Action '{}' has two overloads with the same parameter types.",
                        name
                    ),
                    Some("Give the overloads different parameter types, or remove one.".into()),
                ));
            }
            prev.push(types);
        }

        let mut result: HashMap<String, Vec<ActionSignature>> = HashMap::new();
        for (name, oi, params, _) in &overload_decls {
            let types = params
                .iter()
                .enumerate()
                .map(|(i, _)| solver.param_type(name, *oi, i))
                .collect();
            result.entry(name.to_string()).or_default().push(ActionSignature {
                params: types,
                ret: Type::Void,
            });
        }
        // Record the resolutions for the main pass and the code generator.
        self.call_targets = resolver.resolved;
        Ok(result)
    }

    fn analyze_stmt(&mut self, stmt: &Stmt) -> Result<(), Diagnostic> {
        match stmt {
            Stmt::Import { span, .. } => {
                // The module loader removes top-level imports before
                // analysis, so one that reaches here is either nested
                // inside an action (scopes.len() > 1) or the program was
                // analyzed from a bare source string without a file.
                if self.scopes.len() == 1 {
                    return Err(self.error(
                        *span,
                        "import requires a file: it cannot be resolved from a bare source string.",
                        Some("Build the project with `nexa build`, or use the file-based API.".into()),
                    ));
                }
                return Err(self.error(
                    *span,
                    "import is only allowed at the top level of a file.",
                    Some("Move the import out of the action body.".into()),
                ));
            }
            Stmt::Let { name, value, span } => {
                let ty = self.analyze_expr(value)?;
                self.declare(name, ty, false, *span)?;
            }
            Stmt::Var { name, value, span } => {
                let ty = self.analyze_expr(value)?;
                self.declare(name, ty, true, *span)?;
            }
            Stmt::Const { name, value, span } => {
                let ty = self.analyze_expr(value)?;
                self.declare(name, ty, false, *span)?;
            }
            Stmt::StructDecl { name, span, .. } => {
                // Resolved by resolve_structs before inference; a struct
                // declaration nested in a block is not supported.
                if self.scopes.len() != 1 {
                    return Err(self.error(
                        *span,
                        format!(
                            "Struct '{}' must be declared at the top level.",
                            name.name
                        ),
                        None,
                    ));
                }
            }
            Stmt::Assign { target, value, .. } => {
                let value_type = self.analyze_expr(value)?;
                match target {
                    Expr::Variable { name } => {
                        let variable = self.lookup_variable(&name.name).ok_or_else(|| {
                            self.error(
                                name.span,
                                format!("Undefined variable '{}'.", name.name),
                                Some("Declare the variable before assigning to it.".into()),
                            )
                        })?;
                        if !variable.mutable {
                            return Err(self.error(
                                name.span,
                                format!("Cannot assign to immutable variable '{}'.", name.name),
                                Some("Use 'var' when the variable needs reassignment.".into()),
                            ));
                        }
                        if variable.ty != value_type {
                            return Err(self.type_error(name.span, &variable.ty, &value_type));
                        }
                        self.record_binding(name.span, variable.slot);
                    }
                    Expr::Field { base, field, span } => {
                        // Field assignment mutates the heap object, not the
                        // binding, so the base variable need not be mutable
                        // (like element assignment through a `let` binding).
                        let base_type = self.analyze_expr(base)?;
                        let fields = self.struct_fields(&base_type).ok_or_else(|| {
                            self.error(
                                *span,
                                "Field assignment requires a struct value.",
                                Some("Assign to a variable, or to a field of a struct.".into()),
                            )
                        })?;
                        let field_ty = fields
                            .iter()
                            .find(|(n, _)| n == &field.name)
                            .map(|(_, t)| t.clone())
                            .ok_or_else(|| {
                                self.error(
                                    field.span,
                                    format!(
                                        "Struct '{}' has no field '{}'.",
                                        match &base_type {
                                            Type::Struct(n) => n.clone(),
                                            _ => unreachable!(),
                                        },
                                        field.name
                                    ),
                                    None,
                                )
                            })?;
                        if field_ty != value_type {
                            return Err(self.type_error(field.span, &field_ty, &value_type));
                        }
                    }
                    _ => unreachable!("the parser only builds Variable or Field targets"),
                }
            }
            Stmt::Action {
                name, params, body, ..
            } => {
                if self.scopes.len() != 1 {
                    return Err(self.error(
                        name.span,
                        "Nested action declarations are not supported.",
                        None,
                    ));
                }
                let index = *self.action_seen.entry(name.name.clone()).or_insert(0);
                self.action_seen.insert(name.name.clone(), index + 1);
                let signature = self.actions.get(&name.name).cloned().unwrap()[index].clone();
                self.push_scope();
                for (param, ty) in params.iter().zip(signature.params.iter()) {
                    self.declare(param, ty.clone(), true, param.span)?;
                }
                for statement in &body.statements {
                    self.analyze_stmt(statement)?;
                }
                self.pop_scope();
            }
            Stmt::If {
                condition,
                then_branch,
                else_branch,
                ..
            } => {
                let condition_type = self.analyze_expr(condition)?;
                self.require_type(&condition_type, &Type::Bool, condition.span())?;
                self.analyze_block(then_branch)?;
                if let Some(block) = else_branch {
                    self.analyze_block(block)?;
                }
            }
            Stmt::While {
                condition, body, ..
            } => {
                let condition_type = self.analyze_expr(condition)?;
                self.require_type(&condition_type, &Type::Bool, condition.span())?;
                self.analyze_block(body)?;
            }
            Stmt::Repeat { count, body, span } => {
                let count_type = self.analyze_expr(count)?;
                self.require_type(&count_type, &Type::Int, count.span())?;
                let slot = self.new_slot(Type::Int);
                self.analyzed
                    .as_mut()
                    .unwrap()
                    .repeat_counters
                    .insert(*span, slot);
                self.analyze_block(body)?;
            }
            Stmt::UiApp { app, .. } => {
                self.analyze_ui_app(app)?;
            }
            Stmt::Expr(expr) => {
                self.analyze_expr(expr)?;
            }
        }
        Ok(())
    }

    fn analyze_block(&mut self, block: &Block) -> Result<(), Diagnostic> {
        self.push_scope();
        for stmt in &block.statements {
            self.analyze_stmt(stmt)?;
        }
        self.pop_scope();
        Ok(())
    }

    // ------------------------------------------------------------------
    // NEXA UI 1.0 semantic analysis (spec sections 3-7).
    // ------------------------------------------------------------------

    fn analyze_ui_app(&mut self, app: &UiApp) -> Result<(), Diagnostic> {
        if self.scopes.len() != 1 {
            return Err(self.error(
                app.span,
                "Nested app(...) blocks are not supported.",
                None,
            ));
        }
        // State declarations are registered before the Window so that
        // every component and handler can refer to them.
        for state in &app.states {
            let ty = self.analyze_expr(&state.value)?;
            match ty {
                Type::Int | Type::Float | Type::String | Type::Bool | Type::Struct(_) => {}
                _ => {
                    return Err(self.error(
                        state.value.span(),
                        format!(
                            "state '{}' must start as Int, Float, String, Bool or a struct, found {:?}.",
                            state.name.name, ty
                        ),
                        None,
                    ));
                }
            }
            self.declare(&state.name, ty, true, state.name.span)?;
            let slot = self
                .analyzed
                .as_ref()
                .unwrap()
                .bindings
                .get(&state.name.span)
                .copied()
                .expect("state binding");
            self.state_slots.insert(slot);
        }
        let window = app.window.as_ref().ok_or_else(|| {
            self.error(
                app.span,
                "A UI application requires exactly one Window.",
                Some("Add a Window { ... } block inside app(...).".into()),
            )
        })?;
        self.analyze_ui_items(&window.items, true)
    }

    fn analyze_ui_items(&mut self, items: &[UiItem], is_window: bool) -> Result<(), Diagnostic> {
        let mut seen: HashSet<String> = HashSet::new();
        for item in items {
            match item {
                UiItem::Property(prop) => {
                    self.analyze_ui_property(prop, is_window, &mut seen)?;
                }
                UiItem::Component(comp) => {
                    self.analyze_ui_component(comp)?;
                }
                UiItem::EventHandler(handler) => {
                    return Err(self.error(
                        handler.span,
                        "on_click is only allowed directly on a Button.",
                        Some("Move the handler inside Button(...) { on_click { ... } }.".into()),
                    ));
                }
                UiItem::ChangeHandler(handler) => {
                    return Err(self.error(
                        handler.span,
                        "on_change is only allowed directly on a TextField or Checkbox.",
                        None,
                    ));
                }
            }
        }
        Ok(())
    }

    fn analyze_ui_property(
        &mut self,
        prop: &UiProperty,
        is_window: bool,
        seen: &mut HashSet<String>,
    ) -> Result<(), Diagnostic> {
        if !seen.insert(prop.name.name.clone()) {
            return Err(self.error(
                prop.name.span,
                format!("Duplicate property '{}'.", prop.name.name),
                None,
            ));
        }
        let expect_args = |n: usize, prop: &UiProperty, this: &Self| -> Result<(), Diagnostic> {
            if prop.args.len() != n {
                return Err(this.error(
                    prop.span,
                    format!(
                        "Property '{}' expects {} argument(s), but received {}.",
                        prop.name.name,
                        n,
                        prop.args.len()
                    ),
                    None,
                ));
            }
            Ok(())
        };
        match prop.name.name.as_str() {
            "title" => {
                if !is_window {
                    return Err(self.error(
                        prop.name.span,
                        "Property 'title' is only allowed on Window.",
                        None,
                    ));
                }
                expect_args(1, prop, self)?;
                let ty = self.analyze_expr(&prop.args[0])?;
                self.require_type(&ty, &Type::String, prop.args[0].span())?;
            }
            "size" => {
                if !is_window {
                    return Err(self.error(
                        prop.name.span,
                        "Property 'size' is only allowed on Window.",
                        None,
                    ));
                }
                expect_args(2, prop, self)?;
                for arg in &prop.args {
                    let ty = self.analyze_expr(arg)?;
                    self.require_type(&ty, &Type::Int, arg.span())?;
                }
            }
            "width" | "height" | "padding" | "margin" | "spacing" => {
                expect_args(1, prop, self)?;
                let ty = self.analyze_expr(&prop.args[0])?;
                if ty != Type::Int && ty != Type::Float {
                    return Err(self.error(
                        prop.args[0].span(),
                        format!(
                            "Property '{}' expects a numeric value, found {:?}.",
                            prop.name.name, ty
                        ),
                        None,
                    ));
                }
            }
            "background" => {
                expect_args(1, prop, self)?;
                let ty = self.analyze_expr(&prop.args[0])?;
                self.require_type(&ty, &Type::String, prop.args[0].span())?;
                if let Expr::Literal {
                    lit: Literal::Str(value),
                    ..
                } = &prop.args[0]
                {
                    if !is_rrggbb(value) {
                        return Err(self.error(
                            prop.args[0].span(),
                            format!(
                                "Background color '{}' is not a valid #RRGGBB color.",
                                value
                            ),
                            Some("Use the form \"#RRGGBB\", for example \"#1E90FF\".".into()),
                        ));
                    }
                }
            }
            "align" => {
                expect_args(1, prop, self)?;
                let ty = self.analyze_expr(&prop.args[0])?;
                self.require_type(&ty, &Type::String, prop.args[0].span())?;
            }
            "visible" => {
                expect_args(1, prop, self)?;
                let ty = self.analyze_expr(&prop.args[0])?;
                self.require_type(&ty, &Type::Bool, prop.args[0].span())?;
            }
            other => {
                return Err(self.error(
                    prop.name.span,
                    format!("Unknown property '{}'.", other),
                    Some(
                        "Valid properties: width, height, padding, margin, spacing, background, align, visible, title (Window only), size (Window only)."
                            .into(),
                    ),
                ));
            }
        }
        Ok(())
    }

    fn analyze_ui_component(&mut self, comp: &UiComponent) -> Result<(), Diagnostic> {
        match comp {
            UiComponent::Layout { items, .. } => self.analyze_ui_items(items, false),
            UiComponent::Text { value, .. } => {
                let ty = self.analyze_expr(value)?;
                match ty {
                    Type::Int | Type::Float | Type::String | Type::Bool => Ok(()),
                    _ => Err(self.error(
                        value.span(),
                        format!("Text() expects Int, Float, String or Bool, found {:?}.", ty),
                        None,
                    )),
                }
            }
            UiComponent::Button { label, handler, .. } => {
                let ty = self.analyze_expr(label)?;
                self.require_type(&ty, &Type::String, label.span())?;
                if let Some(h) = handler {
                    self.analyze_ui_handler_body(&h.body, None)?;
                }
                Ok(())
            }
            UiComponent::TextField { bound, handler, .. } => {
                self.check_ui_bound(bound, &Type::String, "TextField")?;
                if let Some(h) = handler {
                    self.analyze_ui_handler_body(&h.body, Some((&h.param, Type::String)))?;
                }
                Ok(())
            }
            UiComponent::Checkbox { bound, handler, .. } => {
                self.check_ui_bound(bound, &Type::Bool, "Checkbox")?;
                if let Some(h) = handler {
                    self.analyze_ui_handler_body(&h.body, Some((&h.param, Type::Bool)))?;
                }
                Ok(())
            }
            UiComponent::Spacer { .. } | UiComponent::Divider { .. } => Ok(()),
            UiComponent::Image { source, .. } => {
                let ty = self.analyze_expr(source)?;
                self.require_type(&ty, &Type::String, source.span())?;
                Ok(())
            }
        }
    }

    /// TextField/Checkbox must be bound to a `state` variable of the right
    /// type, e.g. `TextField(name)` / `Checkbox(checked)`.
    fn check_ui_bound(&mut self, bound: &Expr, expected: &Type, comp_name: &str) -> Result<(), Diagnostic> {
        let name = match bound {
            Expr::Variable { name } => name,
            _ => {
                return Err(self.error(
                    bound.span(),
                    format!(
                        "{} expects a state variable, for example {}(name).",
                        comp_name, comp_name
                    ),
                    Some("Declare the value with 'state' inside app(...).".into()),
                ));
            }
        };
        // Analyze the bound expression so the backend has its type and
        // binding recorded, like every other expression.
        let ty = self.analyze_expr(bound)?;
        let variable = self.lookup_variable(&name.name).ok_or_else(|| {
            self.error(
                name.span,
                format!("Undefined variable '{}'.", name.name),
                Some("Declare it with 'state' inside app(...).".into()),
            )
        })?;
        if !self.state_slots.contains(&variable.slot) {
            return Err(self.error(
                name.span,
                format!(
                    "{} must be bound to a 'state' variable, but '{}' is not state.",
                    comp_name, name.name
                ),
                None,
            ));
        }
        if &ty != expected {
            return Err(self.type_error(name.span, expected, &ty));
        }
        self.record_binding(name.span, variable.slot);
        Ok(())
    }

    fn analyze_ui_handler_body(
        &mut self,
        body: &Block,
        param: Option<(&Ident, Type)>,
    ) -> Result<(), Diagnostic> {
        self.push_scope();
        if let Some((name, ty)) = param {
            self.declare(name, ty, true, name.span)?;
        }
        for stmt in &body.statements {
            self.analyze_stmt(stmt)?;
        }
        self.pop_scope();
        Ok(())
    }

    fn analyze_expr(&mut self, expr: &Expr) -> Result<Type, Diagnostic> {
        let ty = match expr {
            Expr::Literal { lit, .. } => match lit {
                Literal::Int(_) => Type::Int,
                Literal::Float(_) => Type::Float,
                Literal::Str(_) => Type::String,
                Literal::Bool(_) => Type::Bool,
            },
            Expr::Variable { name } => {
                let variable = self.lookup_variable(&name.name).ok_or_else(|| {
                    self.error(
                        name.span,
                        format!("Undefined variable '{}'.", name.name),
                        Some("Declare the variable before using it.".into()),
                    )
                })?;
                self.record_binding(name.span, variable.slot);
                variable.ty
            }
            Expr::Unary { op, expr, span } => {
                let operand = self.analyze_expr(expr)?;
                match op {
                    UnaryOp::Negate => {
                        if operand != Type::Int && operand != Type::Float {
                            return Err(self.error(
                                *span,
                                "Unary '-' requires a numeric value.",
                                None,
                            ));
                        }
                        operand
                    }
                    UnaryOp::Not => {
                        self.require_type(&operand, &Type::Bool, *span)?;
                        Type::Bool
                    }
                }
            }
            Expr::Binary {
                left,
                op,
                right,
                span,
            } => {
                let left_type = self.analyze_expr(left)?;
                let right_type = self.analyze_expr(right)?;
                match op {
                    BinaryOp::Add => {
                        if left_type == Type::String && right_type == Type::String {
                            Type::String
                        } else if left_type == right_type
                            && (left_type == Type::Int || left_type == Type::Float)
                        {
                            left_type
                        } else {
                            return Err(self.error(
                                *span,
                                "Addition requires two values of the same numeric type or two strings.",
                                None,
                            ));
                        }
                    }
                    BinaryOp::Sub | BinaryOp::Mul | BinaryOp::Div | BinaryOp::Mod => {
                        if left_type == right_type
                            && (left_type == Type::Int || left_type == Type::Float)
                        {
                            left_type
                        } else {
                            return Err(self.error(
                                *span,
                                "Arithmetic operation requires matching numeric types.",
                                None,
                            ));
                        }
                    }
                    BinaryOp::Equal | BinaryOp::NotEqual => {
                        if matches!(left_type, Type::Struct(_))
                            || matches!(right_type, Type::Struct(_))
                        {
                            return Err(self.error(
                                *span,
                                "Struct values cannot be compared with == yet.",
                                Some("Compare their fields instead.".into()),
                            ));
                        }
                        if left_type == right_type && left_type != Type::Void {
                            Type::Bool
                        } else {
                            return Err(self.error(
                                *span,
                                "Equality comparison requires matching non-void types.",
                                None,
                            ));
                        }
                    }
                    BinaryOp::Less | BinaryOp::LessEq | BinaryOp::Greater | BinaryOp::GreaterEq => {
                        if left_type == right_type
                            && (left_type == Type::Int || left_type == Type::Float)
                        {
                            Type::Bool
                        } else {
                            return Err(self.error(
                                *span,
                                "Comparison requires matching numeric types.",
                                None,
                            ));
                        }
                    }
                    BinaryOp::And | BinaryOp::Or => {
                        self.require_type(&left_type, &Type::Bool, left.span())?;
                        self.require_type(&right_type, &Type::Bool, right.span())?;
                        Type::Bool
                    }
                }
            }
            Expr::Call { callee, args, span } => {
                if callee.name == "assert" {
                    if args.len() != 1 {
                        return Err(self.error(
                            *span,
                            "assert() requires exactly one argument.",
                            Some("Example: assert(x > 0)".into()),
                        ));
                    }
                    let argument_type = self.analyze_expr(&args[0])?;
                    self.require_type(&argument_type, &Type::Bool, args[0].span())?;
                    Type::Void
                } else if callee.name == "print" {
                    if args.len() != 1 {
                        return Err(self.error(
                            *span,
                            "print() requires exactly one argument.",
                            Some("Example: print(\"Hello\")".into()),
                        ));
                    }
                    let argument_type = self.analyze_expr(&args[0])?;
                    if argument_type == Type::Void {
                        return Err(self.error(args[0].span(), "Cannot print a void value.", None));
                    }
                    if matches!(argument_type, Type::Struct(_)) {
                        return Err(self.error(
                            args[0].span(),
                            "Cannot print a struct value.",
                            Some("Print a field instead, e.g. `print(point.x)`.".into()),
                        ));
                    }
                    Type::Void
                } else {
                    let overloads = self.actions.get(&callee.name).cloned().ok_or_else(|| {
                        self.error(
                            callee.span,
                            format!("Undefined action '{}'.", callee.name),
                            None,
                        )
                    })?;
                    let target = self.call_targets.get(span).copied().ok_or_else(|| {
                        self.error(
                            *span,
                            format!(
                                "Cannot determine which overload of '{}' to call.",
                                callee.name
                            ),
                            Some("Make the overloads' parameter types differ.".into()),
                        )
                    })?;
                    let signature = &overloads[target];
                    if args.len() != signature.params.len() {
                        return Err(self.error(
                            *span,
                            format!(
                                "Action '{}' expects {} arguments, but received {}.",
                                callee.name,
                                signature.params.len(),
                                args.len()
                            ),
                            None,
                        ));
                    }
                    for (arg, expected) in args.iter().zip(signature.params.iter()) {
                        let actual = self.analyze_expr(arg)?;
                        if &actual != expected {
                            return Err(self.type_error(arg.span(), expected, &actual));
                        }
                    }
                    Type::Void
                }
            }
            Expr::StructLit { name, fields, span } => {
                let def = self.structs.get(&name.name).cloned().ok_or_else(|| {
                    self.error(
                        name.span,
                        format!("Undefined struct '{}'.", name.name),
                        Some("Declare the struct with `struct Name { ... }` first.".into()),
                    )
                })?;
                // Every declared field exactly once.
                for (decl_name, decl_ty) in &def.fields {
                    let provided: Vec<&Expr> = fields
                        .iter()
                        .filter(|(n, _)| &n.name == decl_name)
                        .map(|(_, v)| v)
                        .collect();
                    if provided.len() != 1 {
                        return Err(self.error(
                            *span,
                            format!(
                                "Struct '{}' field '{}' must be given exactly once.",
                                name.name, decl_name
                            ),
                            None,
                        ));
                    }
                    let actual = self.analyze_expr(provided[0])?;
                    if actual != *decl_ty {
                        return Err(self.type_error(provided[0].span(), decl_ty, &actual));
                    }
                }
                for (field_name, _) in fields {
                    if !def.fields.iter().any(|(n, _)| n == &field_name.name) {
                        return Err(self.error(
                            field_name.span,
                            format!(
                                "Struct '{}' has no field '{}'.",
                                name.name, field_name.name
                            ),
                            None,
                        ));
                    }
                }
                Type::Struct(name.name.clone())
            }
            Expr::Field { base, field, span } => {
                let base_type = self.analyze_expr(base)?;
                let fields = self.struct_fields(&base_type).ok_or_else(|| {
                    self.error(
                        *span,
                        "Field access requires a struct value.",
                        Some("Use '.' on a struct value, e.g. `point.x`.".into()),
                    )
                })?;
                fields
                    .iter()
                    .find(|(n, _)| n == &field.name)
                    .map(|(_, t)| t.clone())
                    .ok_or_else(|| {
                        self.error(
                            field.span,
                            format!(
                                "Struct '{}' has no field '{}'.",
                                match &base_type {
                                    Type::Struct(n) => n.clone(),
                                    _ => unreachable!(),
                                },
                                field.name
                            ),
                            None,
                        )
                    })?
            }
        };
        self.analyzed
            .as_mut()
            .unwrap()
            .expr_types
            .insert(expr.span(), ty.clone());
        Ok(ty)
    }

    fn declare(
        &mut self,
        name: &Ident,
        ty: Type,
        mutable: bool,
        _span: Span,
    ) -> Result<(), Diagnostic> {
        if self
            .scopes
            .iter()
            .any(|scope| scope.contains_key(&name.name))
        {
            return Err(self.error(
                name.span,
                format!("Variable '{}' is already declared.", name.name),
                None,
            ));
        }
        let slot = self.new_slot(ty.clone());
        self.record_binding(name.span, slot);
        self.scopes
            .last_mut()
            .unwrap()
            .insert(name.name.clone(), Variable { ty, mutable, slot });
        Ok(())
    }

    fn new_slot(&mut self, ty: Type) -> usize {
        let analyzed = self.analyzed.as_mut().unwrap();
        let slot = analyzed.slot_types.len();
        analyzed.slot_types.push(ty);
        slot
    }

    fn record_binding(&mut self, span: Span, slot: usize) {
        self.analyzed.as_mut().unwrap().bindings.insert(span, slot);
    }

    fn lookup_variable(&self, name: &str) -> Option<Variable> {
        self.scopes
            .iter()
            .rev()
            .find_map(|scope| scope.get(name).cloned())
    }

    fn require_type(&self, actual: &Type, expected: &Type, span: Span) -> Result<(), Diagnostic> {
        if actual != expected {
            return Err(self.type_error(span, expected, actual));
        }
        Ok(())
    }

    fn type_error(&self, span: Span, expected: &Type, actual: &Type) -> Diagnostic {
        self.error(
            span,
            format!(
                "Type mismatch: expected {:?}, found {:?}.",
                expected, actual
            ),
            None,
        )
    }

    fn error(&self, span: Span, message: impl Into<String>, hint: Option<String>) -> Diagnostic {
        Diagnostic::error("Semantic Error", &self.file_name, span, message, hint)
    }

    fn push_scope(&mut self) {
        self.scopes.push(HashMap::new());
    }

    fn pop_scope(&mut self) {
        if self.scopes.len() > 1 {
            self.scopes.pop();
        }
    }
}

// ---------------------------------------------------------------------------
// Monomorphic parameter inference for the existing untyped action syntax.
// Parameters default to String unless numeric/boolean use or a call constrains
// them. This preserves the historical `greet(target)` string behavior while
// allowing numeric actions without introducing type-annotation syntax.
// ---------------------------------------------------------------------------

#[derive(Default)]
struct Inference {
    parent: Vec<usize>,
    ty: Vec<Option<Type>>,
    numeric: Vec<bool>,
    allow_call_constraints: Vec<bool>,
    /// (action name, overload index, parameter index) -> union-find id.
    /// Overloads of one name are separate entries: each definition's
    /// parameters are inferred independently, and call sites pick one.
    ids: HashMap<(String, usize, usize), usize>,
    constraints: Vec<(usize, Type, Span)>,
    conflicts: Vec<(Type, Type, Span)>,
}

impl Inference {
    fn add_param(&mut self, action: &str, overload: usize, index: usize) {
        let id = self.parent.len();
        self.parent.push(id);
        self.ty.push(None);
        self.numeric.push(false);
        self.allow_call_constraints.push(false);
        self.ids
            .insert((action.to_string(), overload, index), id);
    }

    fn find(&mut self, id: usize) -> usize {
        if self.parent[id] != id {
            let root = self.find(self.parent[id]);
            self.parent[id] = root;
        }
        self.parent[id]
    }

    fn link(&mut self, a: usize, b: usize) {
        let ra = self.find(a);
        let rb = self.find(b);
        if ra == rb {
            return;
        }
        if let (Some(a), Some(b)) = (&self.ty[ra], &self.ty[rb]) {
            if a != b {
                self.conflicts
                    .push((a.clone(), b.clone(), Span::new(0, 0, 1, 1)));
            }
        }
        self.parent[rb] = ra;
        self.numeric[ra] |= self.numeric[rb];
        self.allow_call_constraints[ra] |= self.allow_call_constraints[rb];
        if self.ty[ra].is_none() {
            self.ty[ra] = self.ty[rb].clone();
        }
    }

    fn constrain(&mut self, id: usize, ty: Type, span: Span) {
        let root = self.find(id);
        self.allow_call_constraints[root] = true;
        self.constraints.push((id, ty, span));
    }

    fn constrain_call(&mut self, id: usize, ty: Type, span: Span) {
        self.constraints.push((id, ty, span));
    }

    fn allow_call(&mut self, id: usize) {
        let root = self.find(id);
        self.allow_call_constraints[root] = true;
    }

    fn mark_numeric(&mut self, id: usize) {
        let root = self.find(id);
        self.numeric[root] = true;
    }

    fn solve(&mut self) -> Result<(), Diagnostic> {
        if let Some((a, b, span)) = self.conflicts.first() {
            return Err(Diagnostic::error(
                "Semantic Error",
                "<inference>",
                *span,
                format!(
                    "Action parameter is used with incompatible types: {:?} and {:?}.",
                    a, b
                ),
                Some("Use separate actions for different parameter types.".into()),
            ));
        }
        for (id, ty, span) in std::mem::take(&mut self.constraints) {
            let root = self.find(id);
            if let Some(existing) = &self.ty[root] {
                if existing != &ty {
                    return Err(Diagnostic::error(
                        "Semantic Error",
                        "<inference>",
                        span,
                        format!(
                            "Action parameter is used with incompatible types: {:?} and {:?}.",
                            existing, ty
                        ),
                        Some("Use separate actions for different parameter types.".into()),
                    ));
                }
            } else {
                self.ty[root] = Some(ty);
            }
        }
        for i in 0..self.parent.len() {
            let root = self.find(i);
            if self.numeric[root] {
                match &self.ty[root] {
                    None => self.ty[root] = Some(Type::Int),
                    Some(Type::Int) | Some(Type::Float) => {}
                    Some(other) => {
                        return Err(Diagnostic::error(
                            "Semantic Error",
                            "<inference>",
                            Span::new(0, 0, 1, 1),
                            format!(
                                "Action parameter of type {:?} cannot be used numerically.",
                                other
                            ),
                            None,
                        ));
                    }
                }
            }
        }
        Ok(())
    }

    fn param_type(&self, action: &str, overload: usize, index: usize) -> Type {
        let id = self.ids[&(action.to_string(), overload, index)];
        let mut root = id;
        while self.parent[root] != root {
            root = self.parent[root];
        }
        self.ty[root].clone().unwrap_or(Type::String)
    }

    /// The type currently pinned to a parameter, if any. Used while
    /// resolving overloads, before `solve()` finalizes the types.
    /// Read-only (no path compression), so it works from `&self`. Pending
    /// constraints count too: a call resolved earlier in this walk already
    /// pins the parameter for the next call's compatibility check.
    fn root_of(&self, id: usize) -> usize {
        let mut root = id;
        while self.parent[root] != root {
            root = self.parent[root];
        }
        root
    }

    fn current_type(&self, id: usize) -> Option<Type> {
        let root = self.root_of(id);
        if let Some(t) = &self.ty[root] {
            return Some(t.clone());
        }
        for (cid, ty, _) in &self.constraints {
            if self.root_of(*cid) == root {
                return Some(ty.clone());
            }
        }
        None
    }
}

struct InferCtx<'a> {
    action: &'a str,
    /// Which overload of the action is being walked (0 for the top level).
    overload: usize,
    params: &'a [Ident],
    /// Local scope, seeded with the top-level variables and extended as the
    /// walk declares locals, in program order.
    scope: HashMap<String, Type>,
    solver: &'a mut Inference,
    resolver: &'a mut OverloadResolver,
    /// Struct declarations, for resolving a struct literal's type and a
    /// field access's type while inferring parameters.
    structs: &'a HashMap<String, StructDef>,
}

impl<'a> InferCtx<'a> {
    fn param_id(&self, name: &str) -> Option<usize> {
        self.params
            .iter()
            .position(|p| p.name == name)
            .and_then(|i| {
                self.solver
                    .ids
                    .get(&(self.action.to_string(), self.overload, i))
                    .copied()
            })
    }

    fn walk_stmt(&mut self, stmt: &Stmt) {
        match stmt {
            Stmt::Import { .. } | Stmt::StructDecl { .. } => {}
            Stmt::Let { name, value, .. }
            | Stmt::Var { name, value, .. }
            | Stmt::Const { name, value, .. } => {
                self.walk_expr(value);
                if let Some(t) = self.simple_type(value) {
                    self.scope.insert(name.name.clone(), t);
                }
            }
            Stmt::Assign { target, value, .. } => {
                self.walk_expr(value);
                match target {
                    Expr::Variable { name } => {
                        if let Some(id) = self.param_id(&name.name) {
                            if let Some(t) = self.simple_type(value) {
                                self.solver.constrain(id, t, name.span);
                            }
                        }
                    }
                    Expr::Field { base, .. } => {
                        // Walk the base (a call in it must be recorded).
                        // The value's type constrains the field, not the
                        // parameter directly: the parameter's struct type
                        // is pinned by the call site.
                        self.walk_expr(base);
                    }
                    _ => {}
                }
            }
            Stmt::Expr(expr) => self.walk_expr(expr),
            Stmt::If {
                condition,
                then_branch,
                else_branch,
                ..
            } => {
                self.walk_expr(condition);
                if let Some(id) = variable_param(condition).and_then(|n| self.param_id(n)) {
                    self.solver.constrain(id, Type::Bool, condition.span());
                }
                for s in &then_branch.statements {
                    self.walk_stmt(s);
                }
                if let Some(block) = else_branch {
                    for s in &block.statements {
                        self.walk_stmt(s);
                    }
                }
            }
            Stmt::While {
                condition, body, ..
            } => {
                self.walk_expr(condition);
                if let Some(id) = variable_param(condition).and_then(|n| self.param_id(n)) {
                    self.solver.constrain(id, Type::Bool, condition.span());
                }
                for s in &body.statements {
                    self.walk_stmt(s);
                }
            }
            Stmt::Repeat { count, body, .. } => {
                self.walk_expr(count);
                if let Some(id) = variable_param(count).and_then(|n| self.param_id(n)) {
                    self.solver.constrain(id, Type::Int, count.span());
                }
                for s in &body.statements {
                    self.walk_stmt(s);
                }
            }
            Stmt::Action { .. } => {}
            Stmt::UiApp { app, .. } => {
                // UI state variables are program-global: record their types
                // so a handler call argument that reads one has a known type.
                for state in &app.states {
                    if let Some(t) = self.simple_type(&state.value) {
                        self.scope.insert(state.name.name.clone(), t);
                    }
                    self.walk_expr(&state.value);
                }
                if let Some(window) = &app.window {
                    for item in &window.items {
                        self.walk_ui_item(item);
                    }
                }
            }
        }
    }

    fn walk_ui_item(&mut self, item: &UiItem) {
        match item {
            UiItem::Property(prop) => {
                for arg in &prop.args {
                    self.walk_expr(arg);
                }
            }
            UiItem::Component(comp) => self.walk_ui_component(comp),
            UiItem::EventHandler(handler) => {
                for s in &handler.body.statements {
                    self.walk_stmt(s);
                }
            }
            UiItem::ChangeHandler(handler) => {
                for s in &handler.body.statements {
                    self.walk_stmt(s);
                }
            }
        }
    }

    fn walk_ui_component(&mut self, comp: &UiComponent) {
        match comp {
            UiComponent::Layout { items, .. } => {
                for item in items {
                    self.walk_ui_item(item);
                }
            }
            UiComponent::Text { value, .. } | UiComponent::Image { source: value, .. } => {
                self.walk_expr(value);
            }
            UiComponent::Button { label, handler, .. } => {
                self.walk_expr(label);
                if let Some(h) = handler {
                    for s in &h.body.statements {
                        self.walk_stmt(s);
                    }
                }
            }
            UiComponent::TextField { bound, handler, .. }
            | UiComponent::Checkbox { bound, handler, .. } => {
                self.walk_expr(bound);
                if let Some(h) = handler {
                    for s in &h.body.statements {
                        self.walk_stmt(s);
                    }
                }
            }
            UiComponent::Spacer { .. } | UiComponent::Divider { .. } => {}
        }
    }

    fn walk_expr(&mut self, expr: &Expr) {
        match expr {
            Expr::Unary { op, expr, .. } => {
                self.walk_expr(expr);
                if let Expr::Variable { name } = expr.as_ref() {
                    if let Some(id) = self.param_id(&name.name) {
                        match op {
                            UnaryOp::Negate => self.solver.mark_numeric(id),
                            UnaryOp::Not => self.solver.constrain(id, Type::Bool, name.span),
                        }
                    }
                }
            }
            Expr::Binary {
                left, op, right, ..
            } => {
                self.walk_expr(left);
                self.walk_expr(right);
                let numeric = matches!(
                    op,
                    BinaryOp::Sub
                        | BinaryOp::Mul
                        | BinaryOp::Div
                        | BinaryOp::Mod
                        | BinaryOp::Less
                        | BinaryOp::LessEq
                        | BinaryOp::Greater
                        | BinaryOp::GreaterEq
                );
                let lid = variable_param(left).and_then(|n| self.param_id(n));
                let rid = variable_param(right).and_then(|n| self.param_id(n));
                if numeric {
                    if let Some(id) = lid {
                        self.solver.mark_numeric(id);
                    }
                    if let Some(id) = rid {
                        self.solver.mark_numeric(id);
                    }
                    if let Some(t) = self.simple_type(left) {
                        if matches!(t, Type::Int | Type::Float) {
                            if let Some(id) = rid {
                                self.solver.constrain(id, t, left.span());
                            }
                        }
                    }
                    if let Some(t) = self.simple_type(right) {
                        if matches!(t, Type::Int | Type::Float) {
                            if let Some(id) = lid {
                                self.solver.constrain(id, t, right.span());
                            }
                        }
                    }
                }
                if matches!(op, BinaryOp::Equal | BinaryOp::NotEqual) {
                    if let Some(t) = self.simple_type(left) {
                        if let Some(id) = rid {
                            self.solver.constrain(id, t, left.span());
                        }
                    }
                    if let Some(t) = self.simple_type(right) {
                        if let Some(id) = lid {
                            self.solver.constrain(id, t, right.span());
                        }
                    }
                }
                if *op == BinaryOp::Add {
                    if let Some(t) = self.simple_type(left) {
                        if let Some(id) = rid {
                            self.solver.constrain(id, t, right.span());
                        }
                    }
                    if let Some(t) = self.simple_type(right) {
                        if let Some(id) = lid {
                            self.solver.constrain(id, t, left.span());
                        }
                    }
                }
                if *op == BinaryOp::Add {
                    for id in self
                        .add_param_ids(left)
                        .into_iter()
                        .chain(self.add_param_ids(right))
                    {
                        self.solver.allow_call(id);
                    }
                }
                if let (Some(a), Some(b)) = (lid, rid) {
                    self.solver.link(a, b);
                }
                if matches!(op, BinaryOp::And | BinaryOp::Or) {
                    if let Some(id) = lid {
                        self.solver.constrain(id, Type::Bool, left.span());
                    }
                    if let Some(id) = rid {
                        self.solver.constrain(id, Type::Bool, right.span());
                    }
                }
            }
            Expr::Call {
                callee, args, span, ..
            } => {
                for arg in args {
                    self.walk_expr(arg);
                }
                if callee.name == "print" || callee.name == "assert" {
                    return;
                }
                // Record the call site (once) for the unresolved check.
                if !self
                    .resolver
                    .calls
                    .iter()
                    .any(|(s, _, _)| s == span)
                {
                    self.resolver
                        .calls
                        .push((*span, callee.name.clone(), args.len()));
                }
                // Already resolved in an earlier pass, or an earlier
                // resolution already failed: nothing more to do here.
                if self.resolver.resolved.contains_key(span) || self.resolver.error.is_some() {
                    return;
                }
                // Undefined action: the main pass reports it. The overload
                // list is cloned so the resolver can be updated below.
                let Some(overloads) = self.resolver.overloads.get(&callee.name).cloned() else {
                    return;
                };
                let arg_types: Vec<Option<Type>> =
                    args.iter().map(|a| self.simple_type(a)).collect();
                // Candidates: overloads with matching arity whose parameters
                // are compatible with the argument types known so far. An
                // unknown argument type — or an unpinned parameter — matches
                // anything. Score = how many parameters are already pinned
                // to the argument's type: the most specific overload wins.
                let mut candidates: Vec<(usize, usize)> = Vec::new();
                let mut arity_matches = false;
                for (oi, param_ids) in overloads.iter().enumerate() {
                    if param_ids.len() != args.len() {
                        continue;
                    }
                    arity_matches = true;
                    let mut ok = true;
                    let mut score = 0;
                    for (i, id) in param_ids.iter().enumerate() {
                        if let (Some(at), Some(kt)) =
                            (&arg_types[i], &self.solver.current_type(*id))
                        {
                            if at != kt {
                                ok = false;
                                break;
                            }
                            score += 1;
                        }
                    }
                    if ok {
                        candidates.push((oi, score));
                    }
                }
                if !arity_matches {
                    self.resolver.error = Some(Diagnostic::error(
                        "Semantic Error",
                        "<inference>",
                        *span,
                        format!(
                            "Action '{}' has no overload taking {} argument(s).",
                            callee.name,
                            args.len()
                        ),
                        Some(format!(
                            "Available arities: {}.",
                            overloads
                                .iter()
                                .map(|p| p.len().to_string())
                                .collect::<Vec<_>>()
                                .join(", ")
                        )),
                    ));
                    return;
                }
                if candidates.is_empty() {
                    self.resolver.error = Some(Diagnostic::error(
                        "Semantic Error",
                        "<inference>",
                        *span,
                        format!(
                            "No overload of '{}' matches the argument types ({}).",
                            callee.name,
                            arg_types
                                .iter()
                                .map(|t| t
                                    .as_ref()
                                    .map(|t| format!("{:?}", t))
                                    .unwrap_or_else(|| "?".to_string()))
                                .collect::<Vec<_>>()
                                .join(", ")
                        ),
                        Some("Define an overload whose parameters have those types.".into()),
                    ));
                    return;
                }
                let best = candidates.iter().map(|(_, s)| s).max().copied().unwrap_or(0);
                let winners: Vec<usize> = candidates
                    .iter()
                    .filter(|(_, s)| *s == best)
                    .map(|(oi, _)| *oi)
                    .collect();
                if winners.len() != 1 {
                    // Tied: a later pass may pin a parameter and break it;
                    // if it never breaks, the unresolved check reports it.
                    return;
                }
                let target = winners[0];
                let param_ids = &overloads[target];
                for (index, arg) in args.iter().enumerate() {
                    let id = param_ids[index];
                    if let Some(t) = self.simple_type(arg) {
                        self.solver.constrain_call(id, t, arg.span());
                    }
                    if let Some(name) = variable_param(arg) {
                        if let Some(source) = self.param_id(name) {
                            self.solver.link(source, id);
                        }
                    }
                }
                self.resolver.resolved.insert(*span, target);
            }
            Expr::StructLit { fields, .. } => {
                for (_, value) in fields {
                    self.walk_expr(value);
                }
            }
            Expr::Field { base, .. } => {
                self.walk_expr(base);
            }
            _ => {}
        }
    }

    fn add_param_ids(&self, expr: &Expr) -> Vec<usize> {
        let mut ids = Vec::new();
        match expr {
            Expr::Variable { name } => {
                if let Some(id) = self.param_id(&name.name) {
                    ids.push(id);
                }
            }
            Expr::Binary { left, right, .. } => {
                ids.extend(self.add_param_ids(left));
                ids.extend(self.add_param_ids(right));
            }
            Expr::Unary { expr, .. } => ids.extend(self.add_param_ids(expr)),
            Expr::Field { base, .. } => ids.extend(self.add_param_ids(base)),
            Expr::StructLit { fields, .. } => {
                for (_, value) in fields {
                    ids.extend(self.add_param_ids(value));
                }
            }
            _ => {}
        }
        ids
    }

    fn simple_type(&self, expr: &Expr) -> Option<Type> {
        match expr {
            Expr::Literal { lit, .. } => Some(match lit {
                Literal::Int(_) => Type::Int,
                Literal::Float(_) => Type::Float,
                Literal::Str(_) => Type::String,
                Literal::Bool(_) => Type::Bool,
            }),
            Expr::Variable { name } => {
                // A parameter of the enclosing action: its type so far, if
                // pinned. Otherwise a local or top-level variable in scope.
                if let Some(id) = self.param_id(&name.name) {
                    self.solver.current_type(id)
                } else {
                    self.scope.get(&name.name).cloned()
                }
            }
            Expr::Unary { op, expr, .. } => self.simple_type(expr).map(|t| match op {
                UnaryOp::Not => Type::Bool,
                UnaryOp::Negate => t,
            }),
            Expr::Binary {
                left, op, right, ..
            } => {
                let l = self.simple_type(left)?;
                let r = self.simple_type(right)?;
                if l != r {
                    return None;
                }
                match op {
                    BinaryOp::Add
                    | BinaryOp::Sub
                    | BinaryOp::Mul
                    | BinaryOp::Div
                    | BinaryOp::Mod => Some(l),
                    _ => Some(Type::Bool),
                }
            }
            Expr::StructLit { name, .. } => Some(Type::Struct(name.name.clone())),
            Expr::Field { base, field, .. } => {
                let base_ty = self.simple_type(base)?;
                match base_ty {
                    Type::Struct(ref n) => self.structs.get(n).and_then(|d| {
                        d.fields
                            .iter()
                            .find(|(f, _)| f == &field.name)
                            .map(|(_, t)| t.clone())
                    }),
                    _ => None,
                }
            }
            _ => None,
        }
    }
}

/// Types of the top-level variables, computed in program order. The
/// inference walker seeds its scope with these, so a call argument that is
/// a top-level variable (or an expression over one) has a known type.
fn infer_top_scope(
    program: &Program,
    structs: &HashMap<String, StructDef>,
) -> HashMap<String, Type> {
    let mut scope = HashMap::new();
    for stmt in &program.statements {
        if let Stmt::Let { name, value, .. }
        | Stmt::Var { name, value, .. }
        | Stmt::Const { name, value, .. } = stmt
        {
            if let Some(t) = simple_expr_type(value, &scope, structs) {
                scope.insert(name.name.clone(), t);
            }
        }
    }
    scope
}

/// The type of a simple expression, if it can be known without inference:
/// literals, variables already in scope, and same-typed binary operations.
/// Calls have no value on this branch (all actions are void), so they
/// contribute nothing.
fn simple_expr_type(
    expr: &Expr,
    scope: &HashMap<String, Type>,
    structs: &HashMap<String, StructDef>,
) -> Option<Type> {
    match expr {
        Expr::Literal { lit, .. } => Some(match lit {
            Literal::Int(_) => Type::Int,
            Literal::Float(_) => Type::Float,
            Literal::Str(_) => Type::String,
            Literal::Bool(_) => Type::Bool,
        }),
        Expr::Variable { name } => scope.get(&name.name).cloned(),
        Expr::Unary { op, expr, .. } => simple_expr_type(expr, scope, structs).map(|t| match op {
            UnaryOp::Not => Type::Bool,
            UnaryOp::Negate => t,
        }),
        Expr::Binary {
            left, op, right, ..
        } => {
            let l = simple_expr_type(left, scope, structs)?;
            let r = simple_expr_type(right, scope, structs)?;
            if l != r {
                return None;
            }
            match op {
                BinaryOp::Add
                | BinaryOp::Sub
                | BinaryOp::Mul
                | BinaryOp::Div
                | BinaryOp::Mod => Some(l),
                _ => Some(Type::Bool),
            }
        }
        Expr::StructLit { name, .. } => Some(Type::Struct(name.name.clone())),
        Expr::Field { base, field, .. } => {
            let base_ty = simple_expr_type(base, scope, structs)?;
            match base_ty {
                Type::Struct(ref n) => structs.get(n).and_then(|d| {
                    d.fields
                        .iter()
                        .find(|(f, _)| f == &field.name)
                        .map(|(_, t)| t.clone())
                }),
                _ => None,
            }
        }
        Expr::Call { .. } => None,
    }
}

/// Overload resolution state, shared across the inference walk passes.
/// Each definition of a name is one overload, in definition order; a call
/// site resolves to the most specific overload compatible with its
/// argument types.
struct OverloadResolver {
    /// name -> per-overload parameter solver ids, in definition order.
    overloads: HashMap<String, Vec<Vec<usize>>>,
    /// Resolved call sites: call span -> overload index.
    resolved: HashMap<Span, usize>,
    /// Every call site seen (span, callee, argument count), for the
    /// unresolved check after the walk passes.
    calls: Vec<(Span, String, usize)>,
    /// The first resolution error (reported after the walks).
    error: Option<Diagnostic>,
}

fn variable_param(expr: &Expr) -> Option<&str> {
    if let Expr::Variable { name } = expr {
        Some(&name.name)
    } else {
        None
    }
}

fn is_rrggbb(value: &str) -> bool {
    value.len() == 7
        && value.starts_with('#')
        && value[1..].chars().all(|c| c.is_ascii_hexdigit())
}
