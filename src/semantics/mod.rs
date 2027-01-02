pub mod inlining;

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
    /// Hidden slots of each `for` loop, keyed by the loop's span:
    /// the retained array being iterated and the iteration counter.
    /// The item (and index) are ordinary bindings, found through
    /// `bindings` like any other variable.
    pub for_loops: HashMap<Span, ForLoopSlots>,
    /// One signature per overload of each action name, in definition order.
    pub actions: HashMap<String, Vec<ActionSignature>>,
    /// Which overload each call site resolved to (call span -> overload index).
    pub call_targets: HashMap<Span, usize>,
    /// Slots stored in the backend's global state array instead of a
    /// stack frame: `state` variables declared inside an `app` block
    /// (shared by handlers and the render function) and top-level
    /// variables (shared by `main` and every action that reads or
    /// writes them — a frame slot would be a different location in
    /// each function).
    pub state_slots: HashSet<usize>,
    /// Struct declarations, by name, in declaration order of their fields.
    /// The native backend uses this to lay out struct values and to emit
    /// a release helper per struct type.
    pub structs: HashMap<String, StructDef>,
    /// Enum declarations, by name, variants in declaration order (the
    /// tag of a variant is its index). The native backend uses this
    /// to emit the immortal singleton blocks, the print helper and
    /// the release helper per enum type.
    pub enums: HashMap<String, EnumDef>,
}

/// A struct declaration's resolved fields: (field name, field type).
#[derive(Debug, Clone)]
pub struct StructDef {
    pub fields: Vec<(String, Type)>,
    pub span: Span,
}

/// An enum declaration's variants, in declaration order (the tag of a
/// variant is its index).
#[derive(Debug, Clone)]
pub struct EnumDef {
    /// Type parameter names (`["T"]` for `enum Option<T>`); empty
    /// for a non-generic enum. Payload types may mention them as
    /// `Type::Param` until a use site substitutes type arguments.
    pub type_params: Vec<String>,
    pub variants: Vec<EnumVariantDef>,
    pub span: Span,
}

/// The hidden slots a `for` loop iterates with (see
/// `AnalyzedProgram::for_loops`).
#[derive(Debug, Clone, Copy)]
pub struct ForLoopSlots {
    /// The array being iterated, retained for the loop's duration.
    pub array: usize,
    /// The index of the next element to bind.
    pub counter: usize,
}

/// One variant of an enum declaration: its name and the resolved
/// payload types (`Circle(Float)` is `[Float]`, `Point` is `[]`).
#[derive(Debug, Clone)]
pub struct EnumVariantDef {
    pub name: String,
    pub payload: Vec<Type>,
}

impl EnumDef {
    /// The variant names in declaration order, for diagnostics.
    pub fn variant_names(&self) -> Vec<String> {
        self.variants.iter().map(|v| v.name.clone()).collect()
    }

    /// The payload types of one variant, by name.
    pub fn payload_of(&self, variant: &str) -> Option<&[Type]> {
        self.variants
            .iter()
            .find(|v| v.name == variant)
            .map(|v| v.payload.as_slice())
    }

    /// The first variant's name, for "write a variant, e.g. X.Y" hints.
    pub fn first_variant_name(&self) -> String {
        self.variants
            .first()
            .map(|v| v.name.clone())
            .unwrap_or_default()
    }

    /// How many payload words the heap block holds: the widest
    /// variant's payload count. Every payload-carrying value of the
    /// enum allocates the same fixed-size block
    /// (`[refcount][tag][payload...]`), whatever variant it is.
    pub fn max_payload(&self) -> usize {
        self.variants.iter().map(|v| v.payload.len()).max().unwrap_or(0)
    }

    /// The payload types of one variant with this enum's type
    /// parameters replaced by `args` (the instantiation's type
    /// arguments). For a non-generic enum this is just the declared
    /// payload.
    /// This definition with type parameters replaced by `args`
    /// throughout the variant payloads — the monomorphized shape
    /// code generation emits helpers for.
    pub fn instantiated(&self, args: &[Type]) -> EnumDef {
        EnumDef {
            type_params: Vec::new(),
            variants: self
                .variants
                .iter()
                .map(|v| EnumVariantDef {
                    name: v.name.clone(),
                    payload: v
                        .payload
                        .iter()
                        .map(|ty| substitute_params(ty, &self.type_params, args))
                        .collect(),
                })
                .collect(),
            span: self.span,
        }
    }

    pub fn payload_for(&self, variant: &str, args: &[Type]) -> Option<Vec<Type>> {
        self.payload_of(variant).map(|payload| {
            payload
                .iter()
                .map(|ty| substitute_params(ty, &self.type_params, args))
                .collect()
        })
    }
}

/// Replace `Type::Param(name)` by the corresponding type argument,
/// recursively through array elements and enum type arguments.
/// A parameter with no matching argument (an arity mismatch the
/// analyzer rejects earlier) is left as-is.
pub fn substitute_params(ty: &Type, params: &[String], args: &[Type]) -> Type {
    match ty {
        Type::Param(name) => params
            .iter()
            .position(|p| p == name)
            .and_then(|i| args.get(i))
            .cloned()
            .unwrap_or_else(|| ty.clone()),
        Type::Array(elem) => Type::Array(Box::new(substitute_params(elem, params, args))),
        Type::Enum(name, inner) => Type::Enum(
            name.clone(),
            inner
                .iter()
                .map(|a| substitute_params(a, params, args))
                .collect(),
        ),
        Type::Function { params: ps, ret } => Type::Function {
            params: ps
                .iter()
                .map(|t| substitute_params(t, params, args))
                .collect(),
            ret: Box::new(substitute_params(ret, params, args)),
        },
        other => other.clone(),
    }
}

/// Every type reachable from the analyzed program: expression types,
/// slot types, action signatures, struct fields and declared enums,
/// closed under array elements, enum payloads and struct fields. The
/// backends use this to emit exactly the release/print/equality
/// helpers the program needs — including helpers only reachable
/// through a payload (an enum carrying `[Int]` needs the `[Int]`
/// Syntactic nesting depth of a type (`Option<Option<Int>>` is 3).
fn type_depth(ty: &Type) -> usize {
    match ty {
        Type::Array(elem) => 1 + type_depth(elem),
        Type::Enum(_, args) => 1 + args.iter().map(type_depth).max().unwrap_or(0),
        Type::Function { params, ret } => {
            1 + params
                .iter()
                .map(type_depth)
                .chain(std::iter::once(type_depth(ret)))
                .max()
                .unwrap_or(0)
        }
        _ => 1,
    }
}

/// Does this type mention the type parameter `name` anywhere?
fn type_mentions_param(ty: &Type, name: &str) -> bool {
    match ty {
        Type::Param(n) => n == name,
        Type::Array(elem) => type_mentions_param(elem, name),
        Type::Enum(_, args) => args.iter().any(|a| type_mentions_param(a, name)),
        Type::Function { params, ret } => {
            params.iter().any(|t| type_mentions_param(t, name))
                || type_mentions_param(ret, name)
        }
        _ => false,
    }
}

/// Edges from a generic enum definition to the generic enums its
/// payloads mention with one of its own parameters flowing into the
/// type arguments: `(target, expanding)`. An argument that is not
/// exactly a bare parameter makes the edge expanding (see
/// `check_expanding_recursion`).
fn collect_generic_edges(ty: &Type, params: &[String], out: &mut Vec<(String, bool)>) {
    match ty {
        Type::Array(elem) => collect_generic_edges(elem, params, out),
        Type::Enum(name, args) => {
            let flows = args
                .iter()
                .any(|a| params.iter().any(|p| type_mentions_param(a, p)));
            if flows {
                let expanding = args.iter().any(|a| {
                    params.iter().any(|p| type_mentions_param(a, p))
                        && !matches!(a, Type::Param(_))
                });
                out.push((name.clone(), expanding));
            }
            for arg in args {
                collect_generic_edges(arg, params, out);
            }
        }
        Type::Function { params: ps, ret } => {
            for t in ps {
                collect_generic_edges(t, params, out);
            }
            collect_generic_edges(ret, params, out);
        }
        _ => {}
    }
}

/// Can `from` reach `to` following generic-enum edges?
fn reaches(edges: &HashMap<String, Vec<(String, bool)>>, from: &str, to: &str) -> bool {
    let mut seen: Vec<String> = Vec::new();
    let mut worklist = vec![from.to_string()];
    while let Some(name) = worklist.pop() {
        if name == to {
            return true;
        }
        if seen.contains(&name) {
            continue;
        }
        seen.push(name.clone());
        if let Some(list) = edges.get(&name) {
            for (target, _) in list {
                worklist.push(target.clone());
            }
        }
    }
    false
}

/// The inference passes' "not known yet" marker inside a partial
/// type: `Result<String, ?>` is `Enum("Result", [String, HOLE])`.
/// It never appears in the main analysis (which uses real inference
/// variables) or in code generation.
const HOLE: Type = Type::Unknown(u32::MAX);

/// Merge two partial types: a hole takes the other side, composite
/// types merge elementwise, equal concrete types merge, anything
/// else is incompatible (None). This is what lets
/// `return Result.Ok(text)` on one path and `return Result.Err(msg)`
/// on another agree on `Result<String, String>`.
fn merge_partial(a: &Type, b: &Type) -> Option<Type> {
    if *a == HOLE {
        return Some(b.clone());
    }
    if *b == HOLE {
        return Some(a.clone());
    }
    match (a, b) {
        (Type::Array(x), Type::Array(y)) => {
            merge_partial(x, y).map(|elem| Type::Array(Box::new(elem)))
        }
        (Type::Enum(n1, args1), Type::Enum(n2, args2))
            if n1 == n2 && args1.len() == args2.len() =>
        {
            let mut merged = Vec::new();
            for (x, y) in args1.iter().zip(args2.iter()) {
                merged.push(merge_partial(x, y)?);
            }
            Some(Type::Enum(n1.clone(), merged))
        }
        (
            Type::Function {
                params: p1,
                ret: r1,
            },
            Type::Function {
                params: p2,
                ret: r2,
            },
        ) if p1.len() == p2.len() => {
            let mut params = Vec::new();
            for (x, y) in p1.iter().zip(p2.iter()) {
                params.push(merge_partial(x, y)?);
            }
            Some(Type::Function {
                params,
                ret: Box::new(merge_partial(r1, r2)?),
            })
        }
        _ if a == b => Some(a.clone()),
        _ => None,
    }
}

/// Resolve a written type without diagnostics, for the inference
/// passes: None when it names nothing known or the arity is wrong
/// (the main pass reports those errors).
fn resolve_type_expr_simple(
    ty: &TypeExpr,
    structs: &HashMap<String, StructDef>,
    enums: &HashMap<String, EnumDef>,
) -> Option<Type> {
    match ty {
        TypeExpr::Array { elem, .. } => {
            resolve_type_expr_simple(elem, structs, enums).map(|e| Type::Array(Box::new(e)))
        }
        TypeExpr::Named { name, args } => match name.name.as_str() {
            "Int" if args.is_empty() => Some(Type::Int),
            "Float" if args.is_empty() => Some(Type::Float),
            "String" if args.is_empty() => Some(Type::String),
            "Bool" if args.is_empty() => Some(Type::Bool),
            other => {
                if structs.contains_key(other) && args.is_empty() {
                    Some(Type::Struct(other.to_string()))
                } else if let Some(def) = enums.get(other) {
                    if args.len() != def.type_params.len() {
                        return None;
                    }
                    let mut resolved = Vec::new();
                    for arg in args {
                        resolved.push(resolve_type_expr_simple(arg, structs, enums)?);
                    }
                    Some(Type::Enum(other.to_string(), resolved))
                } else {
                    None
                }
            }
        },
    }
}

/// The type of an enum construction as far as the inference passes
/// can tell: explicit type arguments resolve directly; otherwise
/// each type parameter starts as a hole and the payload pattern is
/// matched against the argument types known so far
/// (`Result.Ok(text)` -> `Result<String, ?>`, `Option.None` ->
/// `Option<?>`). None when the enum/variant is unknown or the
/// argument types contradict the payload (main pass reports).
fn simple_enum_type(
    enum_name: &str,
    variant: &str,
    type_args: &[TypeExpr],
    arg_types: &[Option<Type>],
    structs: &HashMap<String, StructDef>,
    enums: &HashMap<String, EnumDef>,
) -> Option<Type> {
    let def = enums.get(enum_name)?;
    let payload = def.payload_of(variant)?;
    if !type_args.is_empty() {
        if type_args.len() != def.type_params.len() {
            return None;
        }
        let mut resolved = Vec::new();
        for arg in type_args {
            resolved.push(resolve_type_expr_simple(arg, structs, enums)?);
        }
        return Some(Type::Enum(enum_name.to_string(), resolved));
    }
    if arg_types.len() != payload.len() {
        return None;
    }
    let mut args: Vec<Type> = vec![HOLE; def.type_params.len()];
    for (pattern, actual) in payload.iter().zip(arg_types.iter()) {
        if let Some(actual) = actual {
            if !match_payload_pattern(pattern, actual, &def.type_params, &mut args) {
                return None;
            }
        }
    }
    Some(Type::Enum(enum_name.to_string(), args))
}

/// Match a declared payload pattern (which may mention type
/// parameters) against a known argument type, filling in `args`.
fn match_payload_pattern(
    pattern: &Type,
    actual: &Type,
    params: &[String],
    args: &mut [Type],
) -> bool {
    match pattern {
        Type::Param(name) => match params.iter().position(|p| p == name) {
            Some(i) => match merge_partial(&args[i], actual) {
                Some(merged) => {
                    args[i] = merged;
                    true
                }
                None => false,
            },
            None => false,
        },
        Type::Array(elem) => match actual {
            Type::Array(actual_elem) => match_payload_pattern(elem, actual_elem, params, args),
            _ => false,
        },
        Type::Enum(name, inner) => match actual {
            Type::Enum(actual_name, actual_args)
                if actual_name == name && actual_args.len() == inner.len() =>
            {
                inner
                    .iter()
                    .zip(actual_args.iter())
                    .all(|(p, a)| match_payload_pattern(p, a, params, args))
            }
            _ => false,
        },
        other => merge_partial(other, actual).is_some(),
    }
}

/// array release helper even when no `[Int]` value is written).
pub fn reachable_types(analyzed: &AnalyzedProgram) -> Vec<Type> {
    let mut worklist: Vec<Type> = Vec::new();
    worklist.extend(analyzed.expr_types.values().cloned());
    worklist.extend(analyzed.slot_types.iter().cloned());
    for sigs in analyzed.actions.values() {
        for sig in sigs {
            worklist.extend(sig.params.iter().cloned());
            worklist.push(sig.ret.clone());
        }
    }
    for def in analyzed.structs.values() {
        worklist.extend(def.fields.iter().map(|(_, ty)| ty.clone()));
    }
    for (name, def) in &analyzed.enums {
        // A generic enum is only reachable through concrete
        // instantiations in use; seeding it bare would emit helpers
        // for a type with unsubstituted parameters (the prelude
        // Option/Result must not count when unused).
        if def.type_params.is_empty() {
            worklist.push(Type::Enum(name.clone(), Vec::new()));
        }
    }
    let mut seen: Vec<Type> = Vec::new();
    while let Some(ty) = worklist.pop() {
        if seen.contains(&ty) {
            continue;
        }
        match &ty {
            Type::Array(elem) => worklist.push((**elem).clone()),
            Type::Enum(name, args) => {
                worklist.extend(args.iter().cloned());
                if let Some(def) = analyzed.enums.get(name) {
                    for variant in &def.variants {
                        for payload_ty in &variant.payload {
                            worklist.push(substitute_params(
                                payload_ty,
                                &def.type_params,
                                args,
                            ));
                        }
                    }
                }
            }
            Type::Struct(name) => {
                if let Some(def) = analyzed.structs.get(name) {
                    worklist.extend(def.fields.iter().map(|(_, t)| t.clone()));
                }
            }
            Type::Function { params, ret } => {
                worklist.extend(params.iter().cloned());
                worklist.push((**ret).clone());
            }
            _ => {}
        }
        seen.push(ty);
    }
    seen
}

#[derive(Debug, Clone)]
pub struct ActionSignature {
    pub params: Vec<Type>,
    pub ret: Type,
}

/// Where a `return` statement is allowed to appear, and what it may return.
/// The analyzer tracks this while walking action and handler bodies.
#[derive(Clone)]
enum RetContext {
    /// Top level of a program: `return` is not allowed at all.
    TopLevel,
    /// A UI event handler: only a bare `return` (early exit) is allowed.
    Handler,
    /// Inside an action: the action's inferred return type.
    Action(Type),
}

#[derive(Clone)]
struct Variable {
    ty: Type,
    mutable: bool,
    slot: usize,
}

/// A check that cannot be decided until an inference variable
/// (`Type::Unknown`, from an empty array literal) is bound. Recorded
/// during the main pass and verified once every binding is known, so
/// e.g. `Text(item)` inside a `ForEach` over a still-empty state list
/// is checked against the element type a later handler appends.
enum DeferredCheck {
    /// The type must end up as one of these (Text() scalars, numeric
    /// operands).
    OneOf {
        ty: Type,
        allowed: Vec<Type>,
        span: Span,
        message: String,
    },
    /// The type must not end up as an array or void (print(), ==).
    NotArrayOrVoid {
        ty: Type,
        span: Span,
        array_message: String,
        void_message: Option<String>,
    },
    /// The type must end up as an array or a string (len()).
    ArrayOrString { ty: Type, span: Span },
    /// `base.field` where the base type was still unknown: the base
    /// must end up as a struct with that field, and the field's type
    /// must unify with the recorded result type.
    Field {
        base: Type,
        field: String,
        result: Type,
        span: Span,
    },
    /// `base[index]` where the base type was still unknown: the base
    /// must end up as an array of the recorded result type.
    Index {
        base: Type,
        result: Type,
        span: Span,
    },
    /// The type must be printable / comparable once its inference
    /// variables are bound: a value that (transitively) contains an
    /// array cannot be printed or compared with `==`, because arrays
    /// themselves cannot. `what` names the operation for the message
    /// ("print" or "compare with ==").
    NoArrayInside {
        ty: Type,
        span: Span,
        what: &'static str,
    },
    /// A `Text(...)` value whose type was still unknown: it must end
    /// up Int, Float, String, Bool or an enum without an array
    /// inside.
    TextValue { ty: Type, span: Span },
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
    /// Enum declarations, by name. Resolved before inference, like
    /// structs, so an enum value's type is known while inferring
    /// action parameters. An enum name can never be a value name
    /// (declaring a variable with an enum's name is an error), which
    /// is what makes `Screen.List` unambiguous next to field access.
    enums: HashMap<String, EnumDef>,
    ret_context: RetContext,
    /// How many loops enclose the statement being analyzed. `break`
    /// and `continue` are errors at depth 0; entering an action or a
    /// UI handler resets it, so a loop can never be broken out of
    /// from inside a nested function.
    loop_depth: usize,
    /// Bindings for inference variables (`Type::Unknown(id)`), created
    /// for empty array literals and bound by unification during the
    /// main pass. Applied to every recorded type before the analyzed
    /// program is returned.
    substitutions: HashMap<u32, Type>,
    /// Next inference-variable id.
    next_unknown: u32,
    /// Where each inference variable came from (the `[]` literal), for
    /// the error when nothing ever pins its element type.
    unknown_origins: Vec<(u32, Span, String, String, String)>,
    /// Checks deferred until inference variables are bound.
    deferred_checks: Vec<DeferredCheck>,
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
            enums: HashMap::new(),
            ret_context: RetContext::TopLevel,
            loop_depth: 0,
            substitutions: HashMap::new(),
            next_unknown: 0,
            unknown_origins: Vec::new(),
            deferred_checks: Vec::new(),
        }
    }

    /// Compatibility entry point: validate without retaining the typed result.
    pub fn analyze(&mut self, program: &Program) -> Result<(), Diagnostic> {
        self.analyze_program(program).map(|_| ())
    }

    pub fn analyze_program(&mut self, program: &Program) -> Result<AnalyzedProgram, Diagnostic> {
        let (analyzed, errors) = self.analyze_program_multi(program);
        match analyzed {
            Some(a) if errors.is_empty() => {
                // Inline calls to tiny actions, then re-analyze the inlined
                // program so the types, bindings and call targets describe the
                // code that is actually generated. If the re-analysis somehow
                // fails, fall back to the un-inlined analysis: the program
                // already checked out, so inlining must not be what fails the
                // build.
                if let Some(inlined) = inlining::inline_small_actions(&a) {
                    if let Ok(reanalyzed) = self.analyze_program(&inlined) {
                        return Ok(reanalyzed);
                    }
                }
                Ok(a)
            }
            // Unreachable by construction: multi only returns no program
            // together with an error. Fall back to a generic diagnostic
            // rather than panicking if that invariant ever breaks.
            _ => Err(errors.into_iter().next().unwrap_or_else(|| {
                Diagnostic::error(
                    "Semantic Error",
                    self.file_name.clone(),
                    Span::new(0, 0, 1, 1),
                    "Analysis failed without a diagnostic.",
                    None,
                )
            })),
        }
    }

    /// Analyze a program, collecting errors instead of stopping at the
    /// first one. The pre-passes (UI shape, struct resolution, overload
    /// inference) still stop at the first error, because the later phases
    /// need their results. The main pass runs statement by statement; a
    /// failing statement is recorded and analysis continues with the next
    /// one, so `ilico check` can report every error in the program at
    /// once. A statement that fails partway can leave scopes pushed or
    /// the return context switched (both are popped or restored only on
    /// success), so both are reset around every statement.
    ///
    /// Returns the analyzed program (only when there were no errors) and
    /// the collected errors, in program order. The analyzed program is
    /// partial when errors were collected; callers that need code
    /// generation must not use it then.
    pub fn analyze_program_multi(
        &mut self,
        program: &Program,
    ) -> (Option<AnalyzedProgram>, Vec<Diagnostic>) {
        self.scopes.clear();
        self.scopes.push(HashMap::new());
        self.actions.clear();
        self.action_seen.clear();
        self.state_slots.clear();
        self.structs.clear();
        self.enums.clear();
        self.substitutions.clear();
        self.next_unknown = 0;
        self.unknown_origins.clear();
        self.deferred_checks.clear();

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
                    && !matches!(stmt, Stmt::Action { .. } | Stmt::StructDecl { .. } | Stmt::EnumDecl { .. })
                {
                    self.set_source_file(program, i);
                    return (
                        None,
                        vec![self.error(
                            stmt.span(),
                            "A UI program can only contain the app and action declarations.",
                            Some("Move ordinary statements inside an event handler, or write a separate non-UI program.".into()),
                        )],
                    );
                }
            }
        }

        // Struct declarations are resolved before inference: a struct
        // literal's type and a field access's type must be known while
        // inferring action parameters. Field types are resolved after all
        // names are collected, so a struct may refer to one declared
        // later in the program.
        if let Err(diag) = self.resolve_types(program) {
            return (None, vec![diag]);
        }

        let mut declarations = Vec::new();
        for (i, stmt) in program.statements.iter().enumerate() {
            self.set_source_file(program, i);
            if let Stmt::Action { name, params, .. } = stmt {
                if name.name == "print" || name.name == "assert" || name.name == "len" || name.name == "append" || name.name == "remove_at" || name.name == "save_text" || name.name == "load_text" || name.name == "split" || name.name == "now" || name.name == "today" || name.name == "format_datetime" || name.name == "json_escape" || name.name == "json_has" || name.name == "json_get_string" || name.name == "json_get_int" || name.name == "json_get_float" || name.name == "json_get_bool" || name.name == "http_get" || name.name == "http_post" || name.name == "http_get_headers" || name.name == "http_post_headers" || name.name == "http_status" || name.name == "substring" || name.name == "char_at" || name.name == "to_string" || name.name == "parse_int" || name.name == "parse_float" || name.name == "args" || name.name == "exit" || name.name == "eprint" {
                    return (
                        None,
                        vec![self.error(
                            name.span,
                            format!("The name '{}' is reserved.", name.name),
                            Some("Choose another action name.".into()),
                        )],
                    );
                }
                // Same name, different overload: allowed. The overloads are
                // told apart by their inferred parameter types, in
                // definition order.
                let mut names = Vec::new();
                for param in params {
                    if names.contains(&param.name) {
                        return (
                            None,
                            vec![self.error(
                                param.span,
                                format!("Duplicate parameter '{}'.", param.name),
                                None,
                            )],
                        );
                    }
                    names.push(param.name.clone());
                }
                declarations.push((name, params.as_slice(), stmt));
            }
        }

        let signatures = match self.infer_actions(&declarations, program) {
            Ok(signatures) => signatures,
            Err(diag) => return (None, vec![diag]),
        };
        self.actions = signatures;

        let analyzed = AnalyzedProgram {
            program: program.clone(),
            expr_types: HashMap::new(),
            bindings: HashMap::new(),
            slot_types: Vec::new(),
            repeat_counters: HashMap::new(),
            for_loops: HashMap::new(),
            actions: self.actions.clone(),
            call_targets: self.call_targets.clone(),
            state_slots: HashSet::new(),
            structs: self.structs.clone(),
            enums: self.enums.clone(),
        };
        self.analyzed = Some(analyzed);

        let mut errors = Vec::new();
        for (i, stmt) in program.statements.iter().enumerate() {
            self.set_source_file(program, i);
            let scope_depth = self.scopes.len();
            let ret_context = self.ret_context.clone();
            let loop_depth = self.loop_depth;
            if let Err(diag) = self.analyze_stmt(stmt) {
                errors.push(diag);
                self.scopes.truncate(scope_depth);
                self.ret_context = ret_context;
                self.loop_depth = loop_depth;
            }
        }

        // Empty-array element types: verify the deferred checks now
        // that unification has bound what it can, report any literal
        // whose element type nothing pinned down, and rewrite every
        // recorded type so no inference variable reaches codegen.
        // Skipped when the main pass already failed: the bindings may
        // be incomplete, and the real errors are already recorded.
        if errors.is_empty() {
            if let Err(diag) = self.resolve_deferred_checks() {
                errors.push(diag);
            }
        }
        if errors.is_empty() {
            // One error per origin site: a construction with two
            // unpinned type arguments reports once, not per argument.
            let mut reported: Vec<(Span, &String)> = Vec::new();
            for (id, span, file, message, hint) in &self.unknown_origins {
                if Self::contains_unknown(&self.apply(&Type::Unknown(*id)))
                    && !reported.contains(&(*span, message))
                {
                    reported.push((*span, message));
                    errors.push(Diagnostic::error(
                        "Semantic Error",
                        file.clone(),
                        *span,
                        message.clone(),
                        Some(hint.clone()),
                    ));
                }
            }
        }
        let mut analyzed = self.analyzed.take().unwrap();
        analyzed.state_slots = self.state_slots.clone();
        if errors.is_empty() {
            for ty in analyzed.expr_types.values_mut() {
                *ty = self.apply(ty);
            }
            for ty in analyzed.slot_types.iter_mut() {
                *ty = self.apply(ty);
            }
            for overloads in analyzed.actions.values_mut() {
                for signature in overloads {
                    for param in signature.params.iter_mut() {
                        *param = self.apply(param);
                    }
                    signature.ret = self.apply(&signature.ret);
                }
            }
            // Monomorphization limits: each distinct generic
            // instantiation emits its own helpers, and a type nested
            // deeper than 64 (Option<Option<...>>) is a runaway
            // definition, not a program. Both are errors with the
            // counts, not silent truncation.
            let reachable = reachable_types(&analyzed);
            let instantiations = reachable
                .iter()
                .filter(|ty| matches!(ty, Type::Enum(_, args) if !args.is_empty()))
                .count();
            let max_depth = reachable.iter().map(type_depth).max().unwrap_or(0);
            let span = program
                .statements
                .first()
                .map(|stmt| stmt.span())
                .unwrap_or(Span::new(0, 0, 1, 1));
            if instantiations > 256 {
                errors.push(self.error(
                    span,
                    format!(
                        "This program uses {} generic enum instantiations; at most 256 are supported.",
                        instantiations
                    ),
                    Some("Use fewer distinct type argument combinations.".into()),
                ));
            } else if max_depth > 64 {
                errors.push(self.error(
                    span,
                    format!(
                        "A type in this program is nested {} levels deep; at most 64 are supported.",
                        max_depth
                    ),
                    Some("Simplify the nested generic type.".into()),
                ));
            }
        }
        (Some(analyzed), errors)
    }

    /// Point diagnostics at the file a top-level statement came from (the
    /// module loader records one per statement; a program parsed from a
    /// single source repeats that file, so this is a no-op there).
    fn set_source_file(&mut self, program: &Program, index: usize) {
        if let Some(file) = program.sources.get(index) {
            self.file_name = file.clone();
        }
    }

    /// Collect the top-level struct and enum declarations and resolve
    /// their field types. Names are collected first, so a declaration
    /// may refer to one declared later; a type name that names no
    /// known type is an error.
    ///
    /// Structs, enums, the built-in types and the reserved names
    /// `Option`/`Result` share one type namespace: declaring a type
    /// whose name is already taken is an error at the later
    /// declaration, naming what took it.
    fn resolve_types(&mut self, program: &Program) -> Result<(), Diagnostic> {
        // (name, kind, file) of every type declared so far, in program
        // order, for the namespace collision messages.
        let mut declared: Vec<(String, &'static str, String)> = Vec::new();
        let mut struct_decls: Vec<(&Ident, &[StructField], Span)> = Vec::new();
        let mut enum_decls: Vec<(&Ident, &[Ident], &[EnumVariant], Span)> = Vec::new();
        for (i, stmt) in program.statements.iter().enumerate() {
            let (name, kind) = match stmt {
                Stmt::StructDecl { name, .. } => (name, "struct"),
                Stmt::EnumDecl { name, .. } => (name, "enum"),
                _ => continue,
            };
            self.set_source_file(program, i);
            if matches!(
                name.name.as_str(),
                "Int" | "Float" | "String" | "Bool" | "Void"
            ) {
                return Err(self.error(
                    name.span,
                    format!("The type name '{}' is reserved.", name.name),
                    Some(format!("Choose another {} name.", kind)),
                ));
            }
            if matches!(name.name.as_str(), "Option" | "Result") {
                return Err(self.error(
                    name.span,
                    format!(
                        "The name '{}' is reserved for the built-in {} type.",
                        name.name, name.name
                    ),
                    Some(format!("Choose another {} name.", kind)),
                ));
            }
            if kind == "enum" && is_builtin_action(&name.name) {
                return Err(self.error(
                    name.span,
                    format!(
                        "Enum '{}' has the same name as the built-in action '{}'.",
                        name.name, name.name
                    ),
                    Some("Choose another enum name.".into()),
                ));
            }
            if let Some((_, prev_kind, prev_file)) =
                declared.iter().find(|(n, _, _)| n == &name.name)
            {
                if *prev_kind == kind {
                    return Err(self.error(
                        name.span,
                        format!(
                            "{} '{}' is already declared (in {}).",
                            capitalize(kind),
                            name.name,
                            prev_file
                        ),
                        Some(format!("Choose another {} name.", kind)),
                    ));
                }
                return Err(self.error(
                    name.span,
                    format!(
                        "The {} name '{}' is already used by {} {} (in {}).",
                        kind,
                        name.name,
                        if *prev_kind == "enum" { "an" } else { "a" },
                        prev_kind,
                        prev_file
                    ),
                    Some(format!("Choose another {} name.", kind)),
                ));
            }
            declared.push((name.name.clone(), kind, self.file_name.clone()));
            match stmt {
                Stmt::StructDecl { name, fields, span } => {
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
                    struct_decls.push((name, fields.as_slice(), *span));
                }
                Stmt::EnumDecl {
                    name,
                    type_params,
                    variants,
                    span,
                } => {
                    if type_params.len() > 4 {
                        return Err(self.error(
                            type_params[4].span,
                            format!(
                                "Enum '{}' declares {} type parameters; at most 4 are supported.",
                                name.name,
                                type_params.len()
                            ),
                            Some("Use fewer type parameters.".into()),
                        ));
                    }
                    for (i, param) in type_params.iter().enumerate() {
                        if type_params[..i].iter().any(|p| p.name == param.name) {
                            return Err(self.error(
                                param.span,
                                format!(
                                    "Enum '{}' declares the type parameter '{}' twice.",
                                    name.name, param.name
                                ),
                                Some("Give each type parameter a different name.".into()),
                            ));
                        }
                        // A parameter may not shadow a type name: in a
                        // payload, `T` must unambiguously mean the
                        // parameter.
                        let collides = matches!(
                            param.name.as_str(),
                            "Int" | "Float" | "String" | "Bool" | "Void" | "Option" | "Result"
                        ) || declared.iter().any(|(n, _, _)| n == &param.name)
                            || program.statements.iter().any(|stmt| match stmt {
                                Stmt::StructDecl { name: n, .. }
                                | Stmt::EnumDecl { name: n, .. } => n.name == param.name,
                                _ => false,
                            });
                        if collides {
                            return Err(self.error(
                                param.span,
                                format!(
                                    "Type parameter '{}' of enum '{}' has the same name as a type.",
                                    param.name, name.name
                                ),
                                Some("Choose another type parameter name, e.g. T.".into()),
                            ));
                        }
                    }
                    if variants.is_empty() {
                        return Err(self.error(
                            *span,
                            format!("Enum '{}' declares no variants.", name.name),
                            Some("Give the enum at least one variant.".into()),
                        ));
                    }
                    let mut seen = Vec::new();
                    for variant in variants {
                        if variant.name.name == "_" {
                            return Err(self.error(
                                variant.name.span,
                                "An enum variant cannot be named '_'.".to_string(),
                                Some("Choose a variant name; '_' is the match wildcard.".into()),
                            ));
                        }
                        if seen.contains(&variant.name.name) {
                            return Err(self.error(
                                variant.name.span,
                                format!(
                                    "Enum '{}' has two variants named '{}'.",
                                    name.name, variant.name.name
                                ),
                                None,
                            ));
                        }
                        seen.push(variant.name.name.clone());
                        match &variant.payload {
                            Some(types) if types.is_empty() => {
                                return Err(self.error(
                                    variant.name.span,
                                    format!(
                                        "Variant '{}' of enum '{}' carries no payload; write it without parentheses.",
                                        variant.name.name, name.name
                                    ),
                                    Some(format!(
                                        "Write `{}` instead of `{}()`.",
                                        variant.name.name, variant.name.name
                                    )),
                                ));
                            }
                            Some(_) | None => {}
                        }
                    }
                    enum_decls.push((name, type_params.as_slice(), variants.as_slice(), *span));
                }
                _ => unreachable!(),
            }
        }
        // The prelude: Option and Result are ordinary generic enums,
        // declared here so every mechanism (construction, match,
        // print, equality, RC) treats them like user enums. Their
        // names are reserved above, so no user declaration collides.
        let prelude_span = Span::new(0, 0, 1, 1);
        self.enums.insert(
            "Option".to_string(),
            EnumDef {
                type_params: vec!["T".to_string()],
                variants: vec![
                    EnumVariantDef {
                        name: "Some".to_string(),
                        payload: vec![Type::Param("T".to_string())],
                    },
                    EnumVariantDef {
                        name: "None".to_string(),
                        payload: Vec::new(),
                    },
                ],
                span: prelude_span,
            },
        );
        self.enums.insert(
            "Result".to_string(),
            EnumDef {
                type_params: vec!["T".to_string(), "E".to_string()],
                variants: vec![
                    EnumVariantDef {
                        name: "Ok".to_string(),
                        payload: vec![Type::Param("T".to_string())],
                    },
                    EnumVariantDef {
                        name: "Err".to_string(),
                        payload: vec![Type::Param("E".to_string())],
                    },
                ],
                span: prelude_span,
            },
        );
        // Register the names first so field types may refer forward.
        for (name, _, span) in &struct_decls {
            self.structs.insert(
                name.name.clone(),
                StructDef {
                    fields: Vec::new(),
                    span: *span,
                },
            );
        }
        for (name, type_params, variants, span) in &enum_decls {
            self.enums.insert(
                name.name.clone(),
                EnumDef {
                    type_params: type_params.iter().map(|p| p.name.clone()).collect(),
                    variants: variants
                        .iter()
                        .map(|v| EnumVariantDef {
                            name: v.name.name.clone(),
                            payload: Vec::new(),
                        })
                        .collect(),
                    span: *span,
                },
            );
        }
        // Resolve field and payload types with every name registered,
        // so declarations may refer to types declared later — and an
        // enum may carry itself (`enum List { Cons(Int, List), Nil }`).
        for (i, stmt) in program.statements.iter().enumerate() {
            match stmt {
                Stmt::StructDecl { name, fields, .. } => {
                    self.set_source_file(program, i);
                    let mut resolved = Vec::new();
                    for field in fields.iter() {
                        let ty = self.resolve_type_expr(&field.ty, false, &[])?;
                        resolved.push((field.name.name.clone(), ty));
                    }
                    self.structs.get_mut(&name.name).unwrap().fields = resolved;
                }
                Stmt::EnumDecl {
                    name,
                    type_params,
                    variants,
                    ..
                } => {
                    self.set_source_file(program, i);
                    let params: Vec<String> =
                        type_params.iter().map(|p| p.name.clone()).collect();
                    let mut resolved = Vec::new();
                    for variant in variants.iter() {
                        let mut payload = Vec::new();
                        if let Some(types) = &variant.payload {
                            for ty in types {
                                payload.push(self.resolve_type_expr(ty, true, &params)?);
                            }
                        }
                        resolved.push(EnumVariantDef {
                            name: variant.name.name.clone(),
                            payload,
                        });
                    }
                    // Every parameter must be carried by some variant:
                    // an unused one could never be inferred from a
                    // value, so `enum Phantom<T> { A(Int) }` is an
                    // error rather than a type that needs annotation
                    // everywhere.
                    for param in type_params.iter() {
                        let used = resolved.iter().any(|v| {
                            v.payload.iter().any(|ty| type_mentions_param(ty, &param.name))
                        });
                        if !used {
                            return Err(self.error(
                                param.span,
                                format!(
                                    "Type parameter '{}' of enum '{}' is never used in a variant payload.",
                                    param.name, name.name
                                ),
                                Some(
                                    "Carry it in a variant, e.g. `Some(T)`, or remove the parameter."
                                        .into(),
                                ),
                            ));
                        }
                    }
                    self.enums.get_mut(&name.name).unwrap().variants = resolved;
                }
                _ => {}
            }
        }
        self.check_expanding_recursion(program)
    }

    /// Reject generic enums whose instantiations grow without bound:
    /// `enum Bad<T> { Wrap(Bad<Option<T>>) }` would need infinitely
    /// many monomorphized helpers. An edge E -> F exists when a
    /// payload of E mentions `F<...>` with one of E's parameters in
    /// the arguments; the edge is *expanding* when such an argument
    /// is not exactly a bare parameter (`Bad<T>` and `Bad<U>` for a
    /// parameter swap are fine, `Bad<Option<T>>` is not). An
    /// expanding edge on a cycle is the error; concrete arguments
    /// (`Bad<Int>`) break the growth and are allowed.
    fn check_expanding_recursion(&self, program: &Program) -> Result<(), Diagnostic> {
        // name -> [(target, expanding)]
        let mut edges: HashMap<String, Vec<(String, bool)>> = HashMap::new();
        for (name, def) in &self.enums {
            if def.type_params.is_empty() {
                continue;
            }
            let mut list: Vec<(String, bool)> = Vec::new();
            for variant in &def.variants {
                for ty in &variant.payload {
                    collect_generic_edges(ty, &def.type_params, &mut list);
                }
            }
            edges.insert(name.clone(), list);
        }
        for (name, list) in &edges {
            for (target, expanding) in list {
                if *expanding && reaches(&edges, target, name) {
                    let span = self.enums.get(name).map(|d| d.span).unwrap_or(Span::new(0, 0, 1, 1));
                    let _ = program;
                    return Err(self.error(
                        span,
                        format!(
                            "Enum '{}' is defined in terms of a larger instantiation of itself (through '{}'), which would need infinitely many types.",
                            name, target
                        ),
                        Some(
                            "Carry the type parameter unchanged, e.g. `Wrap(Bad<T>)`, or use a concrete type argument."
                                .into(),
                        ),
                    ));
                }
            }
        }
        Ok(())
    }

    /// A type as written in a declaration: `Int`, `Float`, `String`,
    /// `Bool`, a struct/enum name declared in this program, a type
    /// parameter of the enclosing generic enum declaration, a generic
    /// instantiation (`Option<Int>`, `Result<String, String>`), or —
    /// in an enum payload, where `allow_array` holds — an array type
    /// (`[Int]`). A struct field may not be an array, directly or
    /// inside type arguments (`Option<[Int]>`): whether a struct may
    /// hold one (which would open reference cycles through field
    /// assignment) is a separate decision.
    fn resolve_type_expr(
        &self,
        ty: &TypeExpr,
        allow_array: bool,
        params: &[String],
    ) -> Result<Type, Diagnostic> {
        match ty {
            TypeExpr::Array { elem, span } => {
                if allow_array {
                    Ok(Type::Array(Box::new(
                        self.resolve_type_expr(elem, true, params)?,
                    )))
                } else {
                    Err(self.error(
                        *span,
                        "Array field types are not supported yet.".to_string(),
                        Some(
                            "Use a named type, e.g. Int, String, or a declared struct or enum."
                                .into(),
                        ),
                    ))
                }
            }
            TypeExpr::Named { name, args } => {
                if params.iter().any(|p| p == &name.name) {
                    if !args.is_empty() {
                        return Err(self.error(
                            name.span,
                            format!(
                                "Type parameter '{}' does not take type arguments.",
                                name.name
                            ),
                            Some(format!("Write just `{}`.", name.name)),
                        ));
                    }
                    return Ok(Type::Param(name.name.clone()));
                }
                match name.name.as_str() {
                    "Int" | "Float" | "String" | "Bool" => {
                        if !args.is_empty() {
                            return Err(self.error(
                                name.span,
                                format!("Type '{}' does not take type arguments.", name.name),
                                Some(format!("Write just `{}`.", name.name)),
                            ));
                        }
                        Ok(match name.name.as_str() {
                            "Int" => Type::Int,
                            "Float" => Type::Float,
                            "String" => Type::String,
                            _ => Type::Bool,
                        })
                    }
                    other => {
                        if self.structs.contains_key(other) {
                            if !args.is_empty() {
                                return Err(self.error(
                                    name.span,
                                    format!(
                                        "Struct '{}' does not take type arguments.",
                                        other
                                    ),
                                    Some(format!("Write just `{}`.", other)),
                                ));
                            }
                            Ok(Type::Struct(other.to_string()))
                        } else if let Some(def) = self.enums.get(other) {
                            if args.len() != def.type_params.len() {
                                let expected = if def.type_params.is_empty() {
                                    format!("Enum '{}' is not generic; write just `{}`.", other, other)
                                } else {
                                    format!(
                                        "Enum '{}' takes {} type argument(s): write `{}<{}>`.",
                                        other,
                                        def.type_params.len(),
                                        other,
                                        def.type_params.join(", ")
                                    )
                                };
                                return Err(self.error(
                                    name.span,
                                    format!(
                                        "Enum '{}' needs {} type argument(s), got {}.",
                                        other,
                                        def.type_params.len(),
                                        args.len()
                                    ),
                                    Some(expected),
                                ));
                            }
                            let mut resolved = Vec::new();
                            for arg in args {
                                resolved.push(self.resolve_type_expr(arg, allow_array, params)?);
                            }
                            Ok(Type::Enum(other.to_string(), resolved))
                        } else {
                            Err(self.error(
                                name.span,
                                format!("Unknown type '{}'.", other),
                                Some(
                                    "Use Int, Float, String, Bool, or a declared struct or enum name."
                                        .into(),
                                ),
                            ))
                        }
                    }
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

    /// Why a value of this type cannot be printed or compared with
    /// `==`, when the reason is an array inside it: arrays themselves
    /// support neither, so neither does a struct or enum that
    /// (transitively) carries one. Returns a phrase naming the
    /// offending field/variant, or None when the type is clean.
    /// Recursive types are visited once per name, so
    /// `enum List { Cons(Int, List), Nil }` terminates.
    fn array_inside(&self, ty: &Type) -> Option<String> {
        fn go(
            analyzer: &SemanticAnalyzer,
            ty: &Type,
            visited: &mut Vec<String>,
        ) -> Option<String> {
            match ty {
                Type::Array(_) => Some("it is an array".to_string()),
                Type::Enum(name, args) => {
                    for arg in args {
                        if let Some(why) = go(analyzer, arg, visited) {
                            return Some(why);
                        }
                    }
                    // Visited per instantiation: Option<Int> being
                    // clean says nothing about Option<[Int]>.
                    let key = format!("{:?}", ty);
                    if visited.contains(&key) {
                        return None;
                    }
                    visited.push(key);
                    let def = analyzer.enums.get(name)?;
                    for variant in &def.variants {
                        for payload_ty in &variant.payload {
                            let substituted =
                                substitute_params(payload_ty, &def.type_params, args);
                            if go(analyzer, &substituted, visited).is_some() {
                                return Some(format!(
                                    "variant '{}' of enum '{}' carries an array",
                                    variant.name, name
                                ));
                            }
                        }
                    }
                    None
                }
                Type::Struct(name) => {
                    if visited.contains(name) {
                        return None;
                    }
                    visited.push(name.clone());
                    let def = analyzer.structs.get(name)?;
                    for (field, field_ty) in &def.fields {
                        if go(analyzer, field_ty, visited).is_some() {
                            return Some(format!(
                                "field '{}' of struct '{}' carries an array",
                                field, name
                            ));
                        }
                    }
                    None
                }
                _ => None,
            }
        }
        go(self, ty, &mut Vec::new())
    }

    /// The diagnostic for printing / comparing / showing a value
    /// whose (fully resolved) type carries an array, if it does.
    fn no_array_inside_error(
        &self,
        resolved: &Type,
        span: Span,
        what: &'static str,
    ) -> Option<Diagnostic> {
        if matches!(resolved, Type::Array(_)) {
            // The bare-array messages at the call sites are more
            // specific; this only adds the nested case.
            return None;
        }
        let why = self.array_inside(resolved)?;
        let message = match what {
            "compare" => format!(
                "Values of type {:?} cannot be compared with ==: {}.",
                resolved, why
            ),
            "text" => format!(
                "Text() cannot show a value of type {:?}: {}.",
                resolved, why
            ),
            _ => format!("Cannot print a value of type {:?}: {}.", resolved, why),
        };
        Some(self.error(
            span,
            message,
            Some(
                "Arrays cannot be printed or compared yet; use match to take the value apart and handle the array itself."
                    .into(),
            ),
        ))
    }

    /// Reject printing / comparing a value whose type carries an
    /// array (see `array_inside`), deferring the check while the
    /// type still has unbound inference variables.
    fn check_no_array_inside(
        &mut self,
        ty: &Type,
        span: Span,
        what: &'static str,
    ) -> Result<(), Diagnostic> {
        let resolved = self.apply(ty);
        if Self::contains_unknown(&resolved) {
            self.deferred_checks.push(DeferredCheck::NoArrayInside {
                ty: ty.clone(),
                span,
                what,
            });
            return Ok(());
        }
        if let Some(diag) = self.no_array_inside_error(&resolved, span, what) {
            return Err(diag);
        }
        Ok(())
    }

    fn infer_actions(
        &mut self,
        declarations: &[(&Ident, &[Ident], &Stmt)],
        program: &Program,
    ) -> Result<HashMap<String, Vec<ActionSignature>>, Diagnostic> {
        let mut solver = Inference::default();
        let top_scope = infer_top_scope(program, &self.structs, &self.enums);

        // Group the definitions by name, in definition order: each one is
        // an overload, and its parameters get their own solver entries.
        let mut overload_index: HashMap<String, usize> = HashMap::new();
        let mut overload_decls: Vec<(&str, usize, &[Ident], &Stmt)> = Vec::new();
        let mut resolver = OverloadResolver {
            overloads: HashMap::new(),
            resolved: HashMap::new(),
            calls: Vec::new(),
            error: None,
            tie_break: false,
            tie_break_losers: HashSet::new(),
        };
        for (name, params, stmt) in declarations {
            let oi = *overload_index.entry(name.name.clone()).or_insert(0);
            overload_index.insert(name.name.clone(), oi + 1);
            let mut param_ids = Vec::new();
            for (index, param) in params.iter().enumerate() {
                solver.add_param(&name.name, oi, index, &param.name);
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
                        file: program
                            .statements
                            .iter()
                            .position(|s| std::ptr::eq(s, *stmt))
                            .and_then(|i| program.sources.get(i))
                            .cloned()
                            .unwrap_or_else(|| self.file_name.clone()),
                        overload: *oi,
                        params,
                        scope: top_scope.clone(),
                        solver: &mut solver,
                        resolver: &mut resolver,
                        structs: &self.structs,
                        enums: &self.enums,
                    };
                    for statement in &body.statements {
                        ctx.walk_stmt(statement);
                    }
                }
            }
            for (i, stmt) in program.statements.iter().enumerate() {
                if !matches!(stmt, Stmt::Action { .. }) {
                    let mut ctx = InferCtx {
                        action: "__top",
                        file: program
                            .sources
                            .get(i)
                            .cloned()
                            .unwrap_or_else(|| self.file_name.clone()),
                        overload: 0,
                        params: &[],
                        scope: top_scope.clone(),
                        solver: &mut solver,
                        resolver: &mut resolver,
                        structs: &self.structs,
                        enums: &self.enums,
                    };
                    ctx.walk_stmt(stmt);
                }
            }
            if resolver.error.is_some() {
                break;
            }
            if resolver.resolved.len() == resolved_before {
                // Quiescence: no pass can pin anything new. If
                // tie-breaking has not been tried yet and calls are still
                // unresolved, enable it and keep walking: the first tied
                // call claims an overload, and the pinning it applies
                // lets later passes resolve the rest. If tie-breaking is
                // already on, the fixpoint is truly reached.
                if !resolver.tie_break
                    && resolver
                        .calls
                        .iter()
                        .any(|(s, _, _, _, _)| !resolver.resolved.contains_key(s))
                {
                    resolver.tie_break = true;
                    continue;
                }
                break;
            }
        }
        if let Some(err) = resolver.error.take() {
            return Err(err);
        }
        for (span, callee, _, file, is_variable) in &resolver.calls {
            if resolver.resolved.contains_key(span) {
                continue;
            }
            // A call that never resolved is not always an ambiguous
            // overload: most often the action simply does not exist.
            // Say so (with the closest known name when there is one)
            // instead of blaming overloads that were never defined.
            if !resolver.overloads.contains_key(callee) {
                let (message, hint) = if let Some(def) = self.enums.get(callee) {
                    (
                        format!("'{}' is an enum, not an action.", callee),
                        Some(format!(
                            "Write a variant, e.g. {}.{}.",
                            callee,
                            def.first_variant_name()
                        )),
                    )
                } else if self.structs.contains_key(callee) {
                    (
                        format!("'{}' is a struct, not an action.", callee),
                        Some(format!(
                            "Write a struct literal, e.g. {} {{ ... }}.",
                            callee
                        )),
                    )
                } else if *is_variable {
                    (
                        format!("'{}' is a variable, not an action.", callee),
                        Some(
                            "Only actions and builtins can be called; a variable holds a value."
                                .into(),
                        ),
                    )
                } else {
                    (
                        format!("Undefined action '{}'.", callee),
                        Some(
                            match did_you_mean(
                                callee,
                                resolver
                                    .overloads
                                    .keys()
                                    .map(|k| k.as_str())
                                    .chain(BUILTIN_ACTIONS.iter().copied()),
                            ) {
                                Some(name) => format!("Did you mean '{}'?", name),
                                None => format!(
                                    "Define it first, e.g. action {}() {{ ... }}.",
                                    callee
                                ),
                            },
                        ),
                    )
                };
                return Err(Diagnostic::error(
                    "Semantic Error",
                    file,
                    *span,
                    message,
                    hint,
                ));
            }
            return Err(Diagnostic::error(
                "Semantic Error",
                file,
                *span,
                format!(
                    "Cannot determine which overload of '{}' to call: several overloads match, and nothing pins the argument types.",
                    callee
                ),
                Some("Make the overloads' parameter types differ, or pass arguments of a known type.".into()),
            ));
        }

        solver.solve()?;

        // Two overloads of one name with identical parameter types can
        // never be told apart, so they are an error. This also keeps the
        // old "duplicate action" rejection for identical definitions,
        // including across imported files. An overload that lost a
        // tie-break is exempt: it was never pinned by a body or a call,
        // so solve() defaulting its numeric parameters to Int must not
        // make it look like a duplicate of the winner.
        let mut seen: HashMap<String, Vec<(usize, Vec<Type>)>> = HashMap::new();
        for (name, oi, params, stmt) in &overload_decls {
            let types: Vec<Type> = params
                .iter()
                .enumerate()
                .map(|(i, _)| solver.param_type(name, *oi, i))
                .collect();
            let prev = seen.entry(name.to_string()).or_default();
            if prev.iter().any(|(prev_oi, t)| {
                *t == types
                    && !resolver
                        .tie_break_losers
                        .contains(&(name.to_string(), *prev_oi))
                    && !resolver
                        .tie_break_losers
                        .contains(&(name.to_string(), *oi))
            }) {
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
            prev.push((*oi, types));
        }

        // A return type is inferred per overload from the `return`
        // statements in that overload's body.
        let ret_types = infer_return_types(
            &overload_decls,
            program,
            &solver,
            &resolver.resolved,
            &self.structs,
            &self.enums,
        )?;

        let mut result: HashMap<String, Vec<ActionSignature>> = HashMap::new();
        for (name, oi, params, stmt) in &overload_decls {
            // Holes left in a partial signature (`Result<String, ?>`
            // from an action that only returns Ok) become real
            // inference variables for the main pass: a caller or the
            // body pins them, and one nothing pins is an origin
            // error at the action. Parameters the solver linked
            // share one freshened type.
            let mut freshened: HashMap<usize, Type> = HashMap::new();
            let mut types = Vec::new();
            for (i, param) in params.iter().enumerate() {
                let ty = solver.param_type(name, *oi, i);
                let root = solver.root_of(solver.ids[&(name.to_string(), *oi, i)]);
                let ty = match freshened.get(&root) {
                    Some(shared) => shared.clone(),
                    None => {
                        let fresh = self.freshen_holes(
                            &ty,
                            stmt.span(),
                            format!(
                                "Cannot infer the type argument of parameter '{}' of action '{}'.",
                                param.name, name
                            ),
                        );
                        freshened.insert(root, fresh.clone());
                        fresh
                    }
                };
                types.push(ty);
            }
            let ret = ret_types
                .get(&(name.to_string(), *oi))
                .cloned()
                .unwrap_or(Type::Void);
            let ret = self.freshen_holes(
                &ret,
                stmt.span(),
                format!(
                    "Cannot infer the type argument of the value action '{}' returns.",
                    name
                ),
            );
            result.entry(name.to_string()).or_default().push(ActionSignature {
                params: types,
                ret,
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
                        Some("Build the project with `ilico build`, or use the file-based API.".into()),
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
                if ty == Type::Void {
                    return Err(self.error(
                        *span,
                        "Cannot use a void value.",
                        Some("Only actions that return a value can be used in an expression.".into()),
                    ));
                }
                self.declare(name, ty, false, *span)?;
            }
            Stmt::Var { name, value, span } => {
                let ty = self.analyze_expr(value)?;
                if ty == Type::Void {
                    return Err(self.error(
                        *span,
                        "Cannot use a void value.",
                        Some("Only actions that return a value can be used in an expression.".into()),
                    ));
                }
                self.declare(name, ty, true, *span)?;
            }
            Stmt::Const { name, value, span } => {
                let ty = self.analyze_expr(value)?;
                if ty == Type::Void {
                    return Err(self.error(
                        *span,
                        "Cannot use a void value.",
                        Some("Only actions that return a value can be used in an expression.".into()),
                    ));
                }
                self.declare(name, ty, false, *span)?;
            }
            Stmt::StructDecl { name, span, .. } => {
                // Resolved by resolve_types before inference; a struct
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
            Stmt::EnumDecl { name, span, .. } => {
                // Resolved by resolve_types before inference; an enum
                // declaration nested in a block is not supported.
                if self.scopes.len() != 1 {
                    return Err(self.error(
                        *span,
                        format!("Enum '{}' must be declared at the top level.", name.name),
                        None,
                    ));
                }
            }
            Stmt::Match {
                target,
                arms,
                keyword_span,
                ..
            } => {
                self.analyze_match(target, arms, *keyword_span)?;
            }
            Stmt::Assign { target, value, .. } => {
                // `Shape.Point = ...` and `Screen = ...`: an enum
                // variant (or the enum name itself) is not a place.
                match target {
                    Expr::EnumLit {
                        enum_name, variant, ..
                    } => {
                        return Err(self.error(
                            variant.span,
                            format!(
                                "Cannot assign to '{}.{}': an enum value is not a variable.",
                                enum_name.name, variant.name
                            ),
                            Some("Assign to a variable holding the enum value instead.".into()),
                        ));
                    }
                    Expr::Field { base, field, .. } => {
                        if let Expr::Variable { name } = base.as_ref() {
                            if self.enums.contains_key(&name.name)
                                && self.lookup_variable(&name.name).is_none()
                            {
                                return Err(self.error(
                                    field.span,
                                    format!(
                                        "Cannot assign to '{}.{}': an enum value is not a variable.",
                                        name.name, field.name
                                    ),
                                    Some(
                                        "Assign to a variable holding the enum value instead."
                                            .into(),
                                    ),
                                ));
                            }
                        }
                    }
                    Expr::Variable { name } => {
                        if self.enums.contains_key(&name.name)
                            && self.lookup_variable(&name.name).is_none()
                        {
                            return Err(self.error(
                                name.span,
                                format!(
                                    "Cannot assign to '{}': it is an enum name, not a variable.",
                                    name.name
                                ),
                                Some(format!(
                                    "Declare a variable first, e.g. var screen = {}.<variant>.",
                                    name.name
                                )),
                            ));
                        }
                    }
                    _ => {}
                }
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
                        if !self.unify(&variable.ty, &value_type) {
                            return Err(self.type_error(name.span, &variable.ty, &value_type));
                        }
                        self.record_binding(name.span, variable.slot);
                    }
                    Expr::Field { base, field, span } => {
                        // Field assignment mutates the heap object, not the
                        // binding, so the base variable need not be mutable
                        // (like element assignment through a `let` binding).
                        let base_type = self.analyze_expr(base)?;
                        if matches!(self.apply(&base_type), Type::Unknown(_)) {
                            // The base is an element of a still-empty
                            // array; defer the struct/field check until
                            // its element type is pinned.
                            let result = self.fresh_derived_unknown();
                            self.deferred_checks.push(DeferredCheck::Field {
                                base: base_type,
                                field: field.name.clone(),
                                result: result.clone(),
                                span: *span,
                            });
                            if !self.unify(&result, &value_type) {
                                return Err(self.type_error(field.span, &result, &value_type));
                            }
                            return Ok(());
                        }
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
                        if !self.unify(&field_ty, &value_type) {
                            return Err(self.type_error(field.span, &field_ty, &value_type));
                        }
                    }
                    Expr::Index {
                        base, index, span, ..
                    } => {
                        // Element assignment: `a[i] = v`. The elements are
                        // mutable through the array reference even when the
                        // binding itself is `let` (only rebinding is
                        // immutable), so no mutability check on the base.
                        let base_type = self.analyze_expr(base)?;
                        let elem_type = match self.apply(&base_type) {
                            Type::Array(elem) => *elem,
                            Type::Unknown(_) => {
                                let result = self.fresh_derived_unknown();
                                self.deferred_checks.push(DeferredCheck::Index {
                                    base: base_type.clone(),
                                    result: result.clone(),
                                    span: *span,
                                });
                                result
                            }
                            other => {
                                return Err(self.error(
                                    *span,
                                    format!("Cannot index a non-array value of type {:?}.", other),
                                    Some("Indexing needs an array, e.g. a[0].".into()),
                                ));
                            }
                        };
                        let index_type = self.analyze_expr(index)?;
                        self.require_type(&index_type, &Type::Int, index.span())?;
                        if !self.unify(&elem_type, &value_type) {
                            return Err(self.type_error(value.span(), &elem_type, &value_type));
                        }
                    }
                    other => {
                        return Err(self.error(
                            other.span(),
                            "Invalid assignment target.",
                            Some("Assign to a variable (x = ...), a struct field (p.x = ...) or an array element (a[i] = ...).".into()),
                        ));
                    }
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
                let prev_context = std::mem::replace(
                    &mut self.ret_context,
                    RetContext::Action(signature.ret.clone()),
                );
                let prev_loop_depth = std::mem::replace(&mut self.loop_depth, 0);
                self.push_scope();
                for (param, ty) in params.iter().zip(signature.params.iter()) {
                    self.declare(param, ty.clone(), true, param.span)?;
                }
                for statement in &body.statements {
                    self.analyze_stmt(statement)?;
                }
                self.pop_scope();
                self.ret_context = prev_context;
                self.loop_depth = prev_loop_depth;
                if signature.ret != Type::Void && !block_definitely_returns(body) {
                    return Err(self.error(
                        name.span,
                        format!(
                            "Action '{}' may finish without returning a value.",
                            name.name
                        ),
                        Some(
                            "Add a return at the end of the action, or make every branch return a value."
                                .into(),
                        ),
                    ));
                }
            }
            Stmt::Return { value, span } => {
                // Clone the context: analyzing the returned expression
                // needs `&mut self`, which cannot coexist with a borrow
                // of the context.
                let ctx = self.ret_context.clone();
                match (&ctx, value) {
                    (RetContext::TopLevel, _) => {
                        return Err(self.error(
                            *span,
                            "return outside of an action.",
                            Some("Move the return inside an action.".into()),
                        ));
                    }
                    (RetContext::Handler, Some(_)) => {
                        return Err(self.error(
                            *span,
                            "An event handler cannot return a value.",
                            Some(
                                "Handlers run for their side effects; store the value in a state variable instead."
                                    .into(),
                            ),
                        ));
                    }
                    (RetContext::Handler, None) => {}
                    (RetContext::Action(ret), None) => {
                        if *ret != Type::Void {
                            return Err(self.error(
                                *span,
                                format!("Action returns {:?}, but this return has no value.", ret),
                                None,
                            ));
                        }
                    }
                    (RetContext::Action(ret), Some(expr)) => {
                        let ty = self.analyze_expr(expr)?;
                        if ty == Type::Void {
                            return Err(self.error(
                                expr.span(),
                                "Cannot return a void value.",
                                None,
                            ));
                        }
                        if *ret == Type::Void && Self::contains_unknown(&self.apply(&ty)) {
                            // The return-type inference could not pin
                            // an element type from this return alone
                            // (e.g. the action only ever returns []).
                            return Err(self.error(
                                expr.span(),
                                "Cannot infer the element type of this empty array from the return alone.",
                                Some(
                                    "Append a value before returning it, or return an array with elements on another path."
                                        .into(),
                                ),
                            ));
                        }
                        self.require_type(&ty, ret, expr.span())?;
                    }
                }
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
                self.loop_depth += 1;
                let result = self.analyze_block(body);
                self.loop_depth -= 1;
                result?;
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
                self.loop_depth += 1;
                let result = self.analyze_block(body);
                self.loop_depth -= 1;
                result?;
            }
            Stmt::For {
                item,
                index,
                iterable,
                body,
                span,
            } => {
                // The iterable is evaluated once and retained by the
                // loop, so appending to (or rebinding) the array
                // variable inside the body does not change what is
                // iterated: `append` is copy-on-write on a shared
                // array, and the loop holds a share. Element writes
                // and `remove_at` act on the shared array itself and
                // are visible to later iterations.
                let iterable_type = self.analyze_expr(iterable)?;
                let elem_ty = match self.apply(&iterable_type) {
                    Type::Array(elem) => *elem,
                    Type::Unknown(_) => {
                        // A still-empty array literal: defer the
                        // element check like indexing does, so a
                        // later append can pin the element type.
                        let result = self.fresh_derived_unknown();
                        self.deferred_checks.push(DeferredCheck::Index {
                            base: iterable_type.clone(),
                            result: result.clone(),
                            span: iterable.span(),
                        });
                        result
                    }
                    Type::String => {
                        return Err(self.error(
                            iterable.span(),
                            "for cannot iterate over a String.",
                            Some(
                                "Iterate over an array, e.g. for x in xs { ... }. For text, split it into parts first, or walk it with a while loop."
                                    .into(),
                            ),
                        ));
                    }
                    other => {
                        return Err(self.error(
                            iterable.span(),
                            format!("for expects an array, found {:?}.", other),
                            Some("Write for item in items { ... } with an array after 'in'.".into()),
                        ));
                    }
                };
                let array_slot = self.new_slot(iterable_type);
                let counter_slot = self.new_slot(Type::Int);
                self.analyzed.as_mut().unwrap().for_loops.insert(
                    *span,
                    ForLoopSlots {
                        array: array_slot,
                        counter: counter_slot,
                    },
                );
                // The item (and index) live in the body scope and are
                // immutable, like `let`: assigning to them does not
                // write back into the array. Like every NEXA binding
                // they cannot shadow an existing name.
                self.push_scope();
                let declared = self.declare(item, elem_ty, false, item.span).and_then(|()| {
                    match index {
                        Some(index) => self.declare(index, Type::Int, false, index.span),
                        None => Ok(()),
                    }
                });
                let result = declared.and_then(|()| {
                    self.loop_depth += 1;
                    let result = body
                        .statements
                        .iter()
                        .try_for_each(|stmt| self.analyze_stmt(stmt));
                    self.loop_depth -= 1;
                    result
                });
                self.pop_scope();
                result?;
            }
            Stmt::Break { span } => {
                if self.loop_depth == 0 {
                    return Err(self.error(
                        *span,
                        "break outside of a loop.",
                        Some("break only works inside a while, repeat or for loop.".into()),
                    ));
                }
            }
            Stmt::Continue { span } => {
                if self.loop_depth == 0 {
                    return Err(self.error(
                        *span,
                        "continue outside of a loop.",
                        Some("continue only works inside a while, repeat or for loop.".into()),
                    ));
                }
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

    /// `match target { Variant { ... } _ { ... } }`: the target must
    /// be an enum value, every pattern must name a variant of that
    /// enum with the right number of payload bindings, no arm may be
    /// duplicated or unreachable, and the arms must cover every
    /// variant (or end with `_`). Checks run in that order, so a
    /// typo'd variant is reported before a missing one. Arm bodies
    /// are analyzed last, in their own scopes, with the pattern
    /// bindings declared as immutable variables of the payload types
    /// (`_` binds nothing).
    fn analyze_match(
        &mut self,
        target: &Expr,
        arms: &[MatchArm],
        keyword_span: Span,
    ) -> Result<(), Diagnostic> {
        let target_type = self.analyze_expr(target)?;
        let resolved = self.apply(&target_type);
        let (enum_name, type_args, def) = match &resolved {
            Type::Enum(name, args) => {
                let def = self.enums.get(name).cloned().unwrap_or(EnumDef {
                    type_params: Vec::new(),
                    variants: Vec::new(),
                    span: target.span(),
                });
                (name.clone(), args.clone(), def)
            }
            Type::Unknown(_) => {
                return Err(self.error(
                    target.span(),
                    "Cannot infer the type of this match target.".to_string(),
                    Some(
                        "Match on a value whose enum type is known, e.g. a variable assigned an enum value."
                            .into(),
                    ),
                ));
            }
            other => {
                return Err(self.error(
                    target.span(),
                    format!("match requires an enum value, found {:?}.", other),
                    Some("Use if/else for non-enum conditions.".into()),
                ));
            }
        };
        let variant_names = def.variant_names();

        // Pattern validity: qualifier, variant existence, and the
        // payload shape (binding count, parentheses).
        for arm in arms {
            if let Pattern::Variant {
                qualifier,
                name,
                bindings,
                has_parens,
                ..
            } = &arm.pattern
            {
                if let Some(qualifier) = qualifier {
                    if qualifier.name != enum_name {
                        return Err(self.error(
                            qualifier.span,
                            format!(
                                "This pattern is qualified with '{}', but the match target is {}.",
                                qualifier.name, enum_name
                            ),
                            Some(format!(
                                "Write the variant bare, e.g. `{}`, or qualify it with {}.",
                                name.name, enum_name
                            )),
                        ));
                    }
                }
                let Some(payload) = def.payload_of(&name.name) else {
                    return Err(self.error(
                        name.span,
                        format!("Enum '{}' has no variant '{}'.", enum_name, name.name),
                        Some(format!(
                            "Variants of {} are: {}.",
                            enum_name,
                            variant_names.join(", ")
                        )),
                    ));
                };
                if payload.is_empty() {
                    if !bindings.is_empty() {
                        return Err(self.error(
                            bindings[0].span,
                            format!(
                                "Variant '{}.{}' carries no payload to bind.",
                                enum_name, name.name
                            ),
                            Some(format!("Write the pattern as `{}`.", name.name)),
                        ));
                    }
                    if *has_parens {
                        return Err(self.error(
                            name.span,
                            format!(
                                "Variant '{}.{}' carries no payload; write the pattern without parentheses.",
                                enum_name, name.name
                            ),
                            Some(format!("Write `{}` instead of `{}()`.", name.name, name.name)),
                        ));
                    }
                } else {
                    if !has_parens {
                        return Err(self.error(
                            name.span,
                            format!(
                                "Variant '{}.{}' carries a payload; bind it in the pattern.",
                                enum_name, name.name
                            ),
                            Some(format!(
                                "Write `{}({})`, or `{}({})` to discard it.",
                                name.name,
                                (0..payload.len())
                                    .map(|i| format!("value{}", i + 1))
                                    .collect::<Vec<_>>()
                                    .join(", "),
                                name.name,
                                vec!["_"; payload.len()].join(", ")
                            )),
                        ));
                    }
                    if bindings.len() != payload.len() {
                        return Err(self.error(
                            name.span,
                            format!(
                                "Variant '{}.{}' carries {} payload value(s), but the pattern binds {}.",
                                enum_name,
                                name.name,
                                payload.len(),
                                bindings.len()
                            ),
                            Some(format!(
                                "Bind {} name(s), using '_' for values you do not need.",
                                payload.len()
                            )),
                        ));
                    }
                    let mut seen: Vec<&str> = Vec::new();
                    for binding in bindings {
                        if binding.name != "_" {
                            if seen.contains(&binding.name.as_str()) {
                                return Err(self.error(
                                    binding.span,
                                    format!(
                                        "Duplicate binding '{}' in this match pattern.",
                                        binding.name
                                    ),
                                    Some("Give each payload value its own name.".into()),
                                ));
                            }
                            seen.push(&binding.name);
                        }
                    }
                }
            }
        }

        // Duplicates and unreachable arms: a variant twice, an arm
        // after `_`, or a `_` after every variant is already covered.
        let mut covered: Vec<String> = Vec::new();
        let mut seen_wildcard = false;
        for arm in arms {
            if seen_wildcard {
                return Err(self.error(
                    arm.pattern.span(),
                    "This match arm is unreachable: the '_' arm before it already matches everything."
                        .to_string(),
                    Some("Remove this arm, or move '_' to the end.".into()),
                ));
            }
            match &arm.pattern {
                Pattern::Wildcard { span } => {
                    if covered.len() == variant_names.len() {
                        return Err(self.error(
                            *span,
                            "This '_' arm is unreachable: every variant is already covered."
                                .to_string(),
                            Some("Remove the '_' arm.".into()),
                        ));
                    }
                    seen_wildcard = true;
                }
                Pattern::Variant { name, .. } => {
                    if covered.contains(&name.name) {
                        return Err(self.error(
                            name.span,
                            format!("Duplicate match arm for variant '{}'.", name.name),
                            Some("Remove one of the two arms.".into()),
                        ));
                    }
                    covered.push(name.name.clone());
                }
            }
        }

        // Exhaustiveness.
        if !seen_wildcard {
            let missing: Vec<&String> = variant_names
                .iter()
                .filter(|v| !covered.contains(v))
                .collect();
            if !missing.is_empty() {
                return Err(self.error(
                    keyword_span,
                    format!(
                        "match is not exhaustive: missing {}.",
                        missing
                            .iter()
                            .map(|v| v.as_str())
                            .collect::<Vec<_>>()
                            .join(", ")
                    ),
                    Some(
                        "Add an arm for each missing variant, or a '_' arm at the end.".into(),
                    ),
                ));
            }
        }

        for arm in arms {
            self.push_scope();
            if let Pattern::Variant { name, bindings, .. } = &arm.pattern {
                // Binding types are the payload with the target's
                // type arguments substituted (`Option<String>`'s
                // Some binds a String).
                let payload = def.payload_for(&name.name, &type_args).unwrap_or_default();
                for (binding, ty) in bindings.iter().zip(payload.iter()) {
                    if binding.name != "_" {
                        // Immutable, like `let`: the payload is part of
                        // the enum value, not a variable to reassign.
                        // `declare` also rejects shadowing and enum
                        // names, as everywhere else.
                        if let Err(diag) = self.declare(binding, ty.clone(), false, binding.span)
                        {
                            self.pop_scope();
                            return Err(diag);
                        }
                    }
                }
            }
            let mut result = Ok(());
            for stmt in &arm.body.statements {
                if let Err(diag) = self.analyze_stmt(stmt) {
                    result = Err(diag);
                    break;
                }
            }
            self.pop_scope();
            result?;
        }
        Ok(())
    }

    /// An enum value `Screen.List` / `Shape.Circle(2.0)` (or the
    /// parenthesized form, which the parser reads as EnumLit): the
    /// enum and variant must exist, the argument count must match
    /// the variant's payload, and each argument must have the
    /// payload type. Returns the enum type.
    fn analyze_enum_value(
        &mut self,
        enum_name: &Ident,
        type_args: &[TypeExpr],
        variant: &Ident,
        args: &[Expr],
        has_parens: bool,
    ) -> Result<Type, Diagnostic> {
        let def = self.enums.get(&enum_name.name).cloned().ok_or_else(|| {
            if self.structs.contains_key(&enum_name.name) {
                self.error(
                    enum_name.span,
                    format!(
                        "'{}' is a struct, not an enum.",
                        enum_name.name
                    ),
                    Some(format!(
                        "Create a struct value with `{} {{ ... }}`, or declare an enum.",
                        enum_name.name
                    )),
                )
            } else if self.lookup_variable(&enum_name.name).is_some() {
                self.error(
                    enum_name.span,
                    format!(
                        "'{}' is a variable; only an enum name may stand before '.{}()'.",
                        enum_name.name, variant.name
                    ),
                    Some("Fields cannot be called. Store the action in a variable first is not supported; call the action by name.".into()),
                )
            } else if self.actions.contains_key(&enum_name.name) {
                self.error(
                    enum_name.span,
                    format!(
                        "'{}' is an action, not an enum.",
                        enum_name.name
                    ),
                    Some(format!("Call it as {}(...).", enum_name.name)),
                )
            } else {
                self.error(
                    enum_name.span,
                    format!("Undefined enum '{}'.", enum_name.name),
                    Some("Declare the enum with `enum Name { ... }` first.".into()),
                )
            }
        })?;
        if type_args.len() != def.type_params.len() && !type_args.is_empty() {
            return Err(self.error(
                enum_name.span,
                format!(
                    "Enum '{}' takes {} type argument(s), got {}.",
                    enum_name.name,
                    def.type_params.len(),
                    type_args.len()
                ),
                Some(if def.type_params.is_empty() {
                    format!("Write {}.{} without type arguments.", enum_name.name, variant.name)
                } else {
                    format!(
                        "Write {}<{}>.{} with the type argument(s).",
                        enum_name.name,
                        def.type_params.join(", "),
                        variant.name
                    )
                }),
            ));
        }
        // The instantiation's type arguments: written explicitly, or
        // fresh inference variables the payload arguments and the
        // surrounding context pin down (`Result.Ok(text)` alone is
        // Result<String, ?> until an Err path or a caller pins E).
        // An argument nothing pins is an origin error at this span.
        let resolved_args: Vec<Type> = if type_args.is_empty() {
            def.type_params
                .iter()
                .map(|_| {
                    self.fresh_unknown_with(
                        enum_name.span,
                        format!(
                            "Cannot infer the type argument of this {} value.",
                            enum_name.name
                        ),
                        format!(
                            "Give it a context that pins the type (an assignment, argument or return), or write it explicitly, e.g. {}<Int>.{}.",
                            enum_name.name, variant.name
                        ),
                    )
                })
                .collect()
        } else {
            let mut resolved = Vec::new();
            for arg in type_args {
                resolved.push(self.resolve_type_expr(arg, true, &[])?);
            }
            resolved
        };
        let Some(payload) = def.payload_for(&variant.name, &resolved_args) else {
            return Err(self.error(
                variant.span,
                format!(
                    "Enum '{}' has no variant '{}'.",
                    enum_name.name, variant.name
                ),
                Some(format!(
                    "Variants of {} are: {}.",
                    enum_name.name,
                    def.variant_names().join(", ")
                )),
            ));
        };
        // Analyze the arguments first so errors inside them are not
        // masked by a shape error.
        let mut arg_types = Vec::new();
        for arg in args {
            arg_types.push(self.analyze_expr(arg)?);
        }
        if payload.is_empty() {
            if !args.is_empty() {
                return Err(self.error(
                    variant.span,
                    format!(
                        "Variant '{}.{}' carries no payload, but {} argument(s) were given.",
                        enum_name.name,
                        variant.name,
                        args.len()
                    ),
                    Some(format!(
                        "Write {}.{} without arguments.",
                        enum_name.name, variant.name
                    )),
                ));
            }
            if has_parens {
                return Err(self.error(
                    variant.span,
                    format!(
                        "Variant '{}.{}' carries no payload; write it without parentheses.",
                        enum_name.name, variant.name
                    ),
                    Some(format!(
                        "Write {}.{} instead of {}.{}().",
                        enum_name.name, variant.name, enum_name.name, variant.name
                    )),
                ));
            }
        } else {
            if !has_parens {
                return Err(self.error(
                    variant.span,
                    format!(
                        "Variant '{}.{}' carries a payload; give it {} argument(s).",
                        enum_name.name,
                        variant.name,
                        payload.len()
                    ),
                    Some(format!(
                        "Write {}.{}(...) with the payload value(s).",
                        enum_name.name, variant.name
                    )),
                ));
            }
            if args.len() != payload.len() {
                return Err(self.error(
                    variant.span,
                    format!(
                        "Variant '{}.{}' expects {} argument(s), but received {}.",
                        enum_name.name,
                        variant.name,
                        payload.len(),
                        args.len()
                    ),
                    None,
                ));
            }
            for (arg, (actual, expected)) in args.iter().zip(arg_types.iter().zip(payload.iter()))
            {
                if !self.unify(actual, expected) {
                    return Err(self.type_error(arg.span(), expected, actual));
                }
            }
        }
        Ok(Type::Enum(enum_name.name.clone(), resolved_args))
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
                Type::Int
                | Type::Float
                | Type::String
                | Type::Bool
                | Type::Struct(_)
                | Type::Enum(_, _)
                | Type::Array(_)
                | Type::Unknown(_) => {}
                _ => {
                    return Err(self.error(
                        state.value.span(),
                        format!(
                            "state '{}' must start as Int, Float, String, Bool, a struct, an enum or an array, found {:?}.",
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
            "width" | "height" | "padding" | "margin" | "spacing" | "font_size" => {
                expect_args(1, prop, self)?;
                let ty = self.analyze_expr(&prop.args[0])?;
                if matches!(self.apply(&ty), Type::Unknown(_)) {
                    self.deferred_checks.push(DeferredCheck::OneOf {
                        ty: ty.clone(),
                        allowed: vec![Type::Int, Type::Float],
                        span: prop.args[0].span(),
                        message: format!("Property '{}' expects a numeric value.", prop.name.name),
                    });
                } else if ty != Type::Int && ty != Type::Float {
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
            "background" | "color" => {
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
                                "Color '{}' is not a valid #RRGGBB color.",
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
            "visible" | "bold" => {
                expect_args(1, prop, self)?;
                let ty = self.analyze_expr(&prop.args[0])?;
                self.require_type(&ty, &Type::Bool, prop.args[0].span())?;
            }
            other => {
                return Err(self.error(
                    prop.name.span,
                    format!("Unknown property '{}'.", other),
                    Some(
                        "Valid properties: width, height, padding, margin, spacing, background, color, font_size, bold, align, visible, title (Window only), size (Window only)."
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
            UiComponent::Text { value, props, .. } => {
                let ty = self.analyze_expr(value)?;
                match self.apply(&ty) {
                    Type::Int | Type::Float | Type::String | Type::Bool => {}
                    Type::Enum(_, _) => {
                        self.check_no_array_inside(&ty, value.span(), "text")?;
                    }
                    Type::Unknown(_) => {
                        self.deferred_checks.push(DeferredCheck::TextValue {
                            ty,
                            span: value.span(),
                        });
                    }
                    _ => {
                        return Err(self.error(
                            value.span(),
                            format!(
                                "Text() expects Int, Float, String, Bool or an enum, found {:?}.",
                                ty
                            ),
                            None,
                        ));
                    }
                }
                let mut seen = HashSet::new();
                for prop in props {
                    self.analyze_ui_property(prop, false, &mut seen)?;
                }
                Ok(())
            }
            UiComponent::Button {
                label,
                handler,
                props,
                ..
            } => {
                let ty = self.analyze_expr(label)?;
                self.require_type(&ty, &Type::String, label.span())?;
                let mut seen = HashSet::new();
                for prop in props {
                    self.analyze_ui_property(prop, false, &mut seen)?;
                }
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
            UiComponent::Checkbox {
                label,
                bound,
                handler,
                ..
            } => {
                if let Some(label) = label {
                    let ty = self.analyze_expr(label)?;
                    self.require_type(&ty, &Type::String, label.span())?;
                } else if matches!(bound, Expr::Literal { lit: Literal::Str(_), .. }) {
                    // Checkbox("Agree") alone: a label with nothing to
                    // bind. Point at the two-argument form instead of
                    // the generic state-variable error.
                    return Err(self.error(
                        bound.span(),
                        "Checkbox with a label also needs a Bool state: Checkbox(\"Agree\", checked)."
                            .to_string(),
                        Some("Declare the value with 'state' inside app(...).".into()),
                    ));
                }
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
            UiComponent::ForEach {
                items,
                item,
                index,
                template,
                ..
            } => {
                let items_ty = self.analyze_expr(items)?;
                let elem_ty = match self.apply(&items_ty) {
                    Type::Array(elem) => *elem,
                    Type::Unknown(_) => {
                        let result = self.fresh_derived_unknown();
                        self.deferred_checks.push(DeferredCheck::Index {
                            base: items_ty.clone(),
                            result: result.clone(),
                            span: items.span(),
                        });
                        result
                    }
                    _ => {
                        return Err(self.error(
                            items.span(),
                            format!("ForEach expects an array, found {:?}.", items_ty),
                            Some(
                                "Pass an array state, for example ForEach(todo, i in todos)."
                                    .into(),
                            ),
                        ));
                    }
                };
                // The item and index live in the global state array (like
                // state variables): the template is compiled as a separate
                // function, so stack slots would not survive the call, and
                // globals also let a nested template read an outer loop's
                // item.
                self.push_scope();
                self.declare(item, elem_ty, true, item.span)?;
                self.declare(index, Type::Int, true, index.span)?;
                if let Some(var) = self.lookup_variable(&item.name) {
                    self.state_slots.insert(var.slot);
                }
                if let Some(var) = self.lookup_variable(&index.name) {
                    self.state_slots.insert(var.slot);
                }
                for t in template {
                    if let UiItem::Property(prop) = t {
                        return Err(self.error(
                            prop.name.span,
                            format!(
                                "Property '{}' is not allowed directly in a ForEach template.",
                                prop.name.name
                            ),
                            Some("Put properties on a component inside the template.".into()),
                        ));
                    }
                }
                let result = self.analyze_ui_items(template, false);
                self.pop_scope();
                result
            }
            UiComponent::If {
                cond,
                then_items,
                else_items,
                ..
            } => {
                let cond_ty = self.analyze_expr(cond)?;
                self.require_type(&cond_ty, &Type::Bool, cond.span())?;
                for branch in [then_items, else_items] {
                    for item in branch {
                        if let UiItem::Property(prop) = item {
                            return Err(self.error(
                                prop.name.span,
                                format!(
                                    "Property '{}' is not allowed directly in an if branch.",
                                    prop.name.name
                                ),
                                Some("Put properties on a component inside the branch.".into()),
                            ));
                        }
                    }
                    self.analyze_ui_items(branch, false)?;
                }
                Ok(())
            }
            UiComponent::Tabs { bound, labels, .. } => {
                self.check_ui_bound(bound, &Type::String, "Tabs")?;
                let labels_ty = self.analyze_expr(labels)?;
                if !self.unify(&labels_ty, &Type::Array(Box::new(Type::String))) {
                    return Err(self.error(
                        labels.span(),
                        format!(
                            "Tabs expects an array of String labels, found {:?}.",
                            labels_ty
                        ),
                        Some("Write Tabs(screen, [\"List\", \"Stats\"]).".into()),
                    ));
                }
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
        if !self.unify(&ty, expected) {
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
        let prev_context = std::mem::replace(&mut self.ret_context, RetContext::Handler);
        let prev_loop_depth = std::mem::replace(&mut self.loop_depth, 0);
        self.push_scope();
        if let Some((name, ty)) = param {
            self.declare(name, ty, true, name.span)?;
        }
        for stmt in &body.statements {
            self.analyze_stmt(stmt)?;
        }
        self.pop_scope();
        self.ret_context = prev_context;
        self.loop_depth = prev_loop_depth;
        Ok(())
    }

    /// Field access on a value whose base type is known: structs
    /// only, with the empty-array element case deferred until the
    /// element type is pinned.
    fn analyze_field_access(
        &mut self,
        base_type: &Type,
        field: &Ident,
        span: Span,
    ) -> Result<Type, Diagnostic> {
        if matches!(self.apply(base_type), Type::Unknown(_)) {
            let result = self.fresh_derived_unknown();
            self.deferred_checks.push(DeferredCheck::Field {
                base: base_type.clone(),
                field: field.name.clone(),
                result: result.clone(),
                span,
            });
            return Ok(result);
        }
        if let Type::Enum(name, _) = self.apply(base_type) {
            return Err(self.error(
                span,
                format!(
                    "Enum '{}' values have no fields ('.{}').",
                    name, field.name
                ),
                Some("Use match to branch on the variant.".into()),
            ));
        }
        let fields = self.struct_fields(base_type).ok_or_else(|| {
            self.error(
                span,
                "Field access requires a struct value.".to_string(),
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
                        match base_type {
                            Type::Struct(n) => n.clone(),
                            _ => unreachable!(),
                        },
                        field.name
                    ),
                    None,
                )
            })
    }

    /// Foundation builtins: substring/char_at/to_string/parse_int/
    /// parse_float. Kept out of `analyze_expr` on purpose: that
    /// function recurses once per syntax-tree level, so locals added
    /// there grow every frame of a deep expression and overflow the
    /// compiler stack on a few-thousand-term chain (the
    /// five_thousand_term_expression regression test).
    #[inline(never)]
    fn analyze_foundation_builtin(
        &mut self,
        callee: &Ident,
        args: &[Expr],
        span: &Span,
    ) -> Result<Type, Diagnostic> {
        // Foundation builtins (src/file_runtime.c).
        // substring(s, start, length) and char_at(s, i) work
        // in bytes, like len(s): indices count bytes, so a
        // multibyte character is several positions and a
        // slice can split it. Both clamp instead of
        // trapping: an out-of-range start/index or a
        // non-positive length reads as "" (absence is a
        // value, like load_text/json_get_*), and a length
        // running past the end is truncated. Negative
        // indices do not count from the end.
        // to_string(x) renders Int/Float/Bool exactly as
        // print does (Float keeps its ".0").
        // parse_int/parse_float accept surrounding
        // whitespace and a sign, and require the whole
        // remaining text to be one number: anything else
        // (empty, trailing garbage, "inf"/"nan") reads as
        // 0 / 0.0, again like json_get_*. An Int overflow
        // clamps to the Int range. There is no Option yet
        // to report failure with; that arrives with enum
        // slice 2.
        let (params, ret, example): (Vec<Type>, Type, &str) =
            match callee.name.as_str() {
                "substring" => (
                    vec![Type::String, Type::Int, Type::Int],
                    Type::String,
                    "substring(text, 0, 3)",
                ),
                "char_at" => (
                    vec![Type::String, Type::Int],
                    Type::String,
                    "char_at(text, 0)",
                ),
                "parse_int" => {
                    (vec![Type::String], Type::Int, "parse_int(text)")
                }
                "parse_float" => {
                    (vec![Type::String], Type::Float, "parse_float(text)")
                }
                // to_string: checked separately below.
                _ => (vec![], Type::String, "to_string(42)"),
            };
        Ok(
            if callee.name == "to_string" {
                if args.len() != 1 {
                    return Err(self.error(
                        *span,
                        "to_string() requires exactly one argument.",
                        Some("Example: to_string(42)".into()),
                    ));
                }
                let argument_type = self.analyze_expr(&args[0])?;
                match self.apply(&argument_type) {
                    Type::Int | Type::Float | Type::Bool => {}
                    Type::Unknown(_) => {
                        self.deferred_checks.push(DeferredCheck::OneOf {
                            ty: argument_type.clone(),
                            allowed: vec![Type::Int, Type::Float, Type::Bool],
                            span: args[0].span(),
                            message: "to_string() requires an Int, Float or Bool."
                                .into(),
                        });
                    }
                    other => {
                        return Err(self.error(
                            args[0].span(),
                            format!(
                                "to_string() requires an Int, Float or Bool, found {:?}.",
                                other
                            ),
                            None,
                        ));
                    }
                }
                Type::String
            } else {
                if args.len() != params.len() {
                    return Err(self.error(
                        *span,
                        format!(
                            "{}() requires exactly {} argument{}.",
                            callee.name,
                            params.len(),
                            if params.len() == 1 { "" } else { "s" }
                        ),
                        Some(format!("Example: {}", example)),
                    ));
                }
                for (arg, ty) in args.iter().zip(params.iter()) {
                    let arg_type = self.analyze_expr(arg)?;
                    self.require_type(&arg_type, ty, arg.span())?;
                }
                ret
            },
        )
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
                if self.lookup_variable(&name.name).is_none()
                    && self.enums.contains_key(&name.name)
                {
                    return Err(self.error(
                        name.span,
                        format!(
                            "'{}' is an enum name, not a value.",
                            name.name
                        ),
                        Some(format!(
                            "Write a variant, e.g. {}.{}.",
                            name.name,
                            self.enums[&name.name].first_variant_name()
                        )),
                    ));
                }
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
                        if matches!(self.apply(&operand), Type::Unknown(_)) {
                            self.deferred_checks.push(DeferredCheck::OneOf {
                                ty: operand.clone(),
                                allowed: vec![Type::Int, Type::Float],
                                span: *span,
                                message: "Unary '-' requires a numeric value.".into(),
                            });
                        } else if operand != Type::Int && operand != Type::Float {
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
                let lt = self.apply(&left_type);
                let rt = self.apply(&right_type);
                let numeric = |t: &Type| matches!(t, Type::Int | Type::Float);
                match op {
                    BinaryOp::Add => {
                        if lt == Type::String && rt == Type::String {
                            Type::String
                        } else if lt == rt && numeric(&lt) {
                            lt
                        } else if matches!(lt, Type::Unknown(_))
                            && (numeric(&rt) || rt == Type::String)
                        {
                            self.unify(&left_type, &right_type);
                            rt
                        } else if matches!(rt, Type::Unknown(_))
                            && (numeric(&lt) || lt == Type::String)
                        {
                            self.unify(&left_type, &right_type);
                            lt
                        } else if matches!(lt, Type::Unknown(_)) && matches!(rt, Type::Unknown(_)) {
                            self.unify(&left_type, &right_type);
                            self.deferred_checks.push(DeferredCheck::OneOf {
                                ty: left_type.clone(),
                                allowed: vec![Type::Int, Type::Float, Type::String],
                                span: *span,
                                message: "Addition requires two values of the same numeric type or two strings.".into(),
                            });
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
                        if lt == rt && numeric(&lt) {
                            lt
                        } else if matches!(lt, Type::Unknown(_)) && numeric(&rt) {
                            self.unify(&left_type, &right_type);
                            rt
                        } else if matches!(rt, Type::Unknown(_)) && numeric(&lt) {
                            self.unify(&left_type, &right_type);
                            lt
                        } else if matches!(lt, Type::Unknown(_)) && matches!(rt, Type::Unknown(_)) {
                            self.unify(&left_type, &right_type);
                            self.deferred_checks.push(DeferredCheck::OneOf {
                                ty: left_type.clone(),
                                allowed: vec![Type::Int, Type::Float],
                                span: *span,
                                message: "Arithmetic operation requires matching numeric types."
                                    .into(),
                            });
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
                        if matches!(lt, Type::Array(_)) || matches!(rt, Type::Array(_)) {
                            return Err(self.error(
                                *span,
                                "Arrays cannot be compared with == yet.",
                                Some("Compare their elements instead, e.g. a[0] == b[0].".into()),
                            ));
                        }
                        let matched = if lt == rt && lt != Type::Void {
                            true
                        } else if matches!(lt, Type::Unknown(_))
                            && matches!(rt, Type::Unknown(_))
                        {
                            self.unify(&left_type, &right_type);
                            self.deferred_checks.push(DeferredCheck::NotArrayOrVoid {
                                ty: left_type.clone(),
                                span: *span,
                                array_message: "Arrays cannot be compared with == yet.".into(),
                                void_message: Some(
                                    "Equality comparison requires matching non-void types.".into(),
                                ),
                            });
                            true
                        } else if (Self::contains_unknown(&lt)
                            || Self::contains_unknown(&rt))
                            && self.unify(&left_type, &right_type)
                        {
                            true
                        } else {
                            false
                        };
                        if !matched {
                            return Err(self.error(
                                *span,
                                "Equality comparison requires matching non-void types.",
                                None,
                            ));
                        }
                        // A struct/enum carrying an array cannot be
                        // compared either (arrays have no ==).
                        self.check_no_array_inside(&left_type, *span, "compare")?;
                        Type::Bool
                    }
                    BinaryOp::Less | BinaryOp::LessEq | BinaryOp::Greater | BinaryOp::GreaterEq => {
                        if lt == rt && numeric(&lt) {
                            Type::Bool
                        } else if matches!(lt, Type::Unknown(_)) && numeric(&rt) {
                            self.unify(&left_type, &right_type);
                            Type::Bool
                        } else if matches!(rt, Type::Unknown(_)) && numeric(&lt) {
                            self.unify(&left_type, &right_type);
                            Type::Bool
                        } else if matches!(lt, Type::Unknown(_)) && matches!(rt, Type::Unknown(_)) {
                            self.unify(&left_type, &right_type);
                            self.deferred_checks.push(DeferredCheck::OneOf {
                                ty: left_type.clone(),
                                allowed: vec![Type::Int, Type::Float],
                                span: *span,
                                message: "Comparison requires matching numeric types.".into(),
                            });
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
                } else if callee.name == "print" || callee.name == "eprint" {
                    // print(value) writes to stdout, eprint(value) to
                    // stderr; both add a trailing newline. eprint
                    // takes the scalar types only (Int/Float/String/
                    // Bool): the struct/enum print helpers write to
                    // stdout, so eprint rejects those with a pointer
                    // to print instead of silently printing a pointer.
                    let is_eprint = callee.name == "eprint";
                    if args.len() != 1 {
                        return Err(self.error(
                            *span,
                            format!("{}() requires exactly one argument.", callee.name),
                            Some(format!("Example: {}(\"Hello\")", callee.name)),
                        ));
                    }
                    let argument_type = self.analyze_expr(&args[0])?;
                    if argument_type == Type::Void {
                        return Err(self.error(
                            args[0].span(),
                            format!("Cannot {} a void value.", callee.name),
                            None,
                        ));
                    }
                    if matches!(self.apply(&argument_type), Type::Unknown(_)) {
                        if is_eprint {
                            self.deferred_checks.push(DeferredCheck::OneOf {
                                ty: argument_type.clone(),
                                allowed: vec![
                                    Type::Int,
                                    Type::Float,
                                    Type::String,
                                    Type::Bool,
                                ],
                                span: args[0].span(),
                                message:
                                    "eprint() requires an Int, Float, String, or Bool value."
                                        .into(),
                            });
                        } else {
                            self.deferred_checks.push(DeferredCheck::NotArrayOrVoid {
                                ty: argument_type.clone(),
                                span: args[0].span(),
                                array_message: "Cannot print an array value.".into(),
                                void_message: Some("Cannot print a void value.".into()),
                            });
                        }
                    }
                    if matches!(argument_type, Type::Array(_)) {
                        return Err(self.error(
                            args[0].span(),
                            format!("Cannot {} an array value.", callee.name),
                            Some(format!(
                                "Print its elements instead, e.g. {}(a[0]).",
                                callee.name
                            )),
                        ));
                    }
                    if is_eprint
                        && matches!(
                            self.apply(&argument_type),
                            Type::Struct(_) | Type::Enum(_, _)
                        )
                    {
                        return Err(self.error(
                            args[0].span(),
                            "eprint() cannot print a struct or enum value.",
                            Some(
                                "eprint takes Int/Float/String/Bool; print a field instead, e.g. eprint(p.x)."
                                    .into(),
                            ),
                        ));
                    }
                    // Nor a struct/enum carrying an array inside.
                    self.check_no_array_inside(
                        &argument_type,
                        args[0].span(),
                        if is_eprint { "eprint" } else { "print" },
                    )?;
                    Type::Void
                } else if callee.name == "append" {
                    // `append` grows an array in place (copy-on-write when
                    // the array is shared, so other aliases keep the old
                    // contents). It is a statement-level builtin: it
                    // returns Void, and its first argument must be an
                    // array variable, so the (possibly new) array pointer
                    // can be stored back into the variable.
                    if args.len() != 2 {
                        return Err(self.error(
                            *span,
                            "append() requires exactly two arguments.",
                            Some("Example: append(scores, 10)".into()),
                        ));
                    }
                    if !matches!(args[0], Expr::Variable { .. }) {
                        return Err(self.error(
                            args[0].span(),
                            "append() requires an array variable as its first argument.",
                            Some("Append to a named array, e.g. append(scores, 10).".into()),
                        ));
                    }
                    let array_type = self.analyze_expr(&args[0])?;
                    let elem_ty = match self.apply(&array_type) {
                        Type::Array(elem) => *elem,
                        Type::Unknown(_) => {
                            let result = self.fresh_derived_unknown();
                            self.deferred_checks.push(DeferredCheck::Index {
                                base: array_type.clone(),
                                result: result.clone(),
                                span: args[0].span(),
                            });
                            result
                        }
                        other => {
                            return Err(self.error(
                                args[0].span(),
                                format!(
                                    "append() requires an array as its first argument, found {:?}.",
                                    other
                                ),
                                None,
                            ));
                        }
                    };
                    let value_type = self.analyze_expr(&args[1])?;
                    if !self.unify(&elem_ty, &value_type) {
                        return Err(self.error(
                            args[1].span(),
                            format!(
                                "append() requires a value of the array's element type, found {:?}.",
                                value_type
                            ),
                            None,
                        ));
                    }
                    Type::Void
                } else if callee.name == "len" {
                    // `len` accepts arrays (length header) and strings
                    // (NUL-terminated); the code generator picks the right
                    // way to read the length from the argument's type.
                    if args.len() != 1 {
                        return Err(self.error(
                            *span,
                            "len() requires exactly one argument.",
                            Some("Example: len(scores)".into()),
                        ));
                    }
                    let argument_type = self.analyze_expr(&args[0])?;
                    match self.apply(&argument_type) {
                        Type::Array(_) | Type::String => Type::Int,
                        Type::Unknown(_) => {
                            self.deferred_checks.push(DeferredCheck::ArrayOrString {
                                ty: argument_type.clone(),
                                span: args[0].span(),
                            });
                            Type::Int
                        }
                        other => {
                            return Err(self.error(
                                args[0].span(),
                                format!("len() requires an array or a string, found {:?}.", other),
                                None,
                            ));
                        }
                    }
                } else if callee.name == "remove_at" {
                    // `remove_at` deletes one element of an array in
                    // place (shifting the tail down), so a list can
                    // shrink as well as grow. Like `append` it returns
                    // Void and its first argument must be an array
                    // variable. An out-of-range index traps at runtime.
                    if args.len() != 2 {
                        return Err(self.error(
                            *span,
                            "remove_at() requires exactly two arguments.",
                            Some("Example: remove_at(scores, 0)".into()),
                        ));
                    }
                    if !matches!(args[0], Expr::Variable { .. }) {
                        return Err(self.error(
                            args[0].span(),
                            "remove_at() requires an array variable as its first argument.",
                            Some("Remove from a named array, e.g. remove_at(scores, 0).".into()),
                        ));
                    }
                    let array_type = self.analyze_expr(&args[0])?;
                    if matches!(self.apply(&array_type), Type::Unknown(_)) {
                        let result = self.fresh_derived_unknown();
                        self.deferred_checks.push(DeferredCheck::Index {
                            base: array_type.clone(),
                            result,
                            span: args[0].span(),
                        });
                    } else if !matches!(array_type, Type::Array(_)) {
                        return Err(self.error(
                            args[0].span(),
                            format!(
                                "remove_at() requires an array as its first argument, found {:?}.",
                                array_type
                            ),
                            None,
                        ));
                    }
                    let index_type = self.analyze_expr(&args[1])?;
                    self.require_type(&index_type, &Type::Int, args[1].span())?;
                    Type::Void
                } else if callee.name == "save_text" {
                    // `save_text(path, text)` overwrites a file with a
                    // string. Paths are used as given (relative to the
                    // working directory); there is no sandbox.
                    if args.len() != 2 {
                        return Err(self.error(
                            *span,
                            "save_text() requires exactly two arguments.",
                            Some("Example: save_text(\"todos.txt\", text)".into()),
                        ));
                    }
                    let path_type = self.analyze_expr(&args[0])?;
                    self.require_type(&path_type, &Type::String, args[0].span())?;
                    let text_type = self.analyze_expr(&args[1])?;
                    self.require_type(&text_type, &Type::String, args[1].span())?;
                    Type::Void
                } else if callee.name == "load_text" {
                    // `load_text(path)` returns the file's contents, or
                    // "" when the file does not exist (first launch).
                    if args.len() != 1 {
                        return Err(self.error(
                            *span,
                            "load_text() requires exactly one argument.",
                            Some("Example: load_text(\"todos.txt\")".into()),
                        ));
                    }
                    let path_type = self.analyze_expr(&args[0])?;
                    self.require_type(&path_type, &Type::String, args[0].span())?;
                    Type::String
                } else if callee.name == "split" {
                    // `split(text, sep)` returns the pieces as [String];
                    // split("", sep) is [].
                    if args.len() != 2 {
                        return Err(self.error(
                            *span,
                            "split() requires exactly two arguments.",
                            Some("Example: split(text, \"\\n\")".into()),
                        ));
                    }
                    let text_type = self.analyze_expr(&args[0])?;
                    self.require_type(&text_type, &Type::String, args[0].span())?;
                    let sep_type = self.analyze_expr(&args[1])?;
                    self.require_type(&sep_type, &Type::String, args[1].span())?;
                    Type::Array(Box::new(Type::String))
                } else if matches!(
                    callee.name.as_str(),
                    "substring" | "char_at" | "to_string" | "parse_int" | "parse_float"
                ) {
                    self.analyze_foundation_builtin(callee, args, span)?
                } else if matches!(
                    callee.name.as_str(),
                    "now"
                        | "today"
                        | "format_datetime"
                        | "json_escape"
                        | "json_has"
                        | "json_get_string"
                        | "json_get_int"
                        | "json_get_float"
                        | "json_get_bool"
                        | "http_get"
                        | "http_post"
                        | "http_get_headers"
                        | "http_post_headers"
                        | "http_status"
                        | "args"
                        | "exit"
                ) {
                    // datetime / JSON / HTTP / CLI builtins
                    // (src/file_runtime.c). http_get/http_post return
                    // the response body ("" on transport failure);
                    // http_status() is the last request's status,
                    // 0 when it never completed.
                    // now() is Unix seconds; today()/format_datetime(ts)
                    // render in local time. JSON extraction reads the
                    // top-level object only; a missing key or wrong
                    // type yields ""/0/0.0/false (json_has tells a
                    // missing key apart from an empty value).
                    let (params, ret, example): (Vec<Type>, Type, &str) =
                        match callee.name.as_str() {
                            "now" => (vec![], Type::Int, "now()"),
                            "today" => (vec![], Type::String, "today()"),
                            "format_datetime" => {
                                (vec![Type::Int], Type::String, "format_datetime(now())")
                            }
                            "json_escape" => {
                                (vec![Type::String], Type::String, "json_escape(name)")
                            }
                            "http_get" => (
                                vec![Type::String],
                                Type::String,
                                "http_get(\"https://example.com\")",
                            ),
                            "http_post" => (
                                vec![Type::String, Type::String],
                                Type::String,
                                "http_post(url, body)",
                            ),
                            "http_get_headers" => (
                                vec![
                                    Type::String,
                                    Type::Array(Box::new(Type::String)),
                                ],
                                Type::String,
                                "http_get_headers(url, headers)",
                            ),
                            "http_post_headers" => (
                                vec![
                                    Type::String,
                                    Type::String,
                                    Type::Array(Box::new(Type::String)),
                                ],
                                Type::String,
                                "http_post_headers(url, body, headers)",
                            ),
                            "http_status" => (vec![], Type::Int, "http_status()"),
                            // args() is the command-line arguments
                            // after the program name, as [String]
                            // ([] when there are none). exit(code)
                            // ends the program with that status; the
                            // code is handed to the OS as-is.
                            "args" => (
                                vec![],
                                Type::Array(Box::new(Type::String)),
                                "args()",
                            ),
                            "exit" => (vec![Type::Int], Type::Void, "exit(1)"),
                            "json_has" | "json_get_bool" => (
                                vec![Type::String, Type::String],
                                Type::Bool,
                                "json_has(text, \"name\")",
                            ),
                            "json_get_string" => (
                                vec![Type::String, Type::String],
                                Type::String,
                                "json_get_string(text, \"name\")",
                            ),
                            "json_get_int" => (
                                vec![Type::String, Type::String],
                                Type::Int,
                                "json_get_int(text, \"age\")",
                            ),
                            _ => (
                                vec![Type::String, Type::String],
                                Type::Float,
                                "json_get_float(text, \"score\")",
                            ),
                        };
                    if args.len() != params.len() {
                        return Err(self.error(
                            *span,
                            format!(
                                "{}() requires exactly {} argument{}.",
                                callee.name,
                                params.len(),
                                if params.len() == 1 { "" } else { "s" }
                            ),
                            Some(format!("Example: {}", example)),
                        ));
                    }
                    for (arg, ty) in args.iter().zip(params.iter()) {
                        let arg_type = self.analyze_expr(arg)?;
                        self.require_type(&arg_type, ty, arg.span())?;
                    }
                    ret
                } else {
                    let overloads = self.actions.get(&callee.name).cloned().ok_or_else(|| {
                        if self.enums.contains_key(&callee.name) {
                            self.error(
                                callee.span,
                                format!("'{}' is an enum, not an action.", callee.name),
                                Some(format!(
                                    "Write a variant, e.g. {}.{}.",
                                    callee.name,
                                    self.enums[&callee.name].first_variant_name()
                                )),
                            )
                        } else {
                            self.error(
                                callee.span,
                                format!("Undefined action '{}'.", callee.name),
                                Some(
                                    match did_you_mean(
                                        &callee.name,
                                        self.actions
                                            .keys()
                                            .map(|k| k.as_str())
                                            .chain(BUILTIN_ACTIONS.iter().copied()),
                                    ) {
                                        Some(name) => format!("Did you mean '{}'?", name),
                                        None => format!(
                                            "Define it first, e.g. action {}() {{ ... }}.",
                                            callee.name
                                        ),
                                    },
                                ),
                            )
                        }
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
                        if !self.unify(&actual, expected) {
                            return Err(self.type_error(arg.span(), expected, &actual));
                        }
                    }
                    signature.ret.clone()
                }
            }
            Expr::StructLit { name, fields, span } => {
                if self.enums.contains_key(&name.name) {
                    return Err(self.error(
                        name.span,
                        format!("'{}' is an enum, not a struct.", name.name),
                        Some(format!(
                            "Write a variant, e.g. {}.{}.",
                            name.name,
                            self.enums[&name.name].first_variant_name()
                        )),
                    ));
                }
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
                    if !self.unify(&actual, decl_ty) {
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
            Expr::EnumLit {
                enum_name,
                type_args,
                variant,
                args,
                has_parens,
                ..
            } => self.analyze_enum_value(enum_name, type_args, variant, args, *has_parens)?,
            Expr::Field { base, field, span } => {
                // `Screen.List`: a bare enum name before the dot is
                // an enum value, not a field access. An enum name
                // can never be a variable, so this is unambiguous.
                if let Expr::Variable { name } = base.as_ref() {
                    if self.lookup_variable(&name.name).is_none() {
                        if self.enums.contains_key(&name.name)
                            || matches!(name.name.as_str(), "Option" | "Result")
                        {
                            self.analyze_enum_value(name, &[], field, &[], false)?
                        } else if self.structs.contains_key(&name.name) {
                            return Err(self.error(
                                name.span,
                                format!(
                                    "'{}' is a struct, not a value; it has no field '{}' to read.",
                                    name.name, field.name
                                ),
                                Some(format!(
                                    "Create a value first, e.g. var p = {} {{ ... }}, then read p.{}.",
                                    name.name, field.name
                                )),
                            ));
                        } else if self.actions.contains_key(&name.name) {
                            return Err(self.error(
                                name.span,
                                format!(
                                    "'{}' is an action, not a value; it has no field '{}'.",
                                    name.name, field.name
                                ),
                                Some(format!("Call it as {}(...).", name.name)),
                            ));
                        } else {
                            // Undefined variable: let the ordinary
                            // path report it.
                            let base_type = self.analyze_expr(base)?;
                            return Err(self.error(
                                *span,
                                format!(
                                    "Field access requires a struct value, found {:?}.",
                                    base_type
                                ),
                                None,
                            ));
                        }
                    } else {
                        let base_type = self.analyze_expr(base)?;
                        self.analyze_field_access(&base_type, field, *span)?
                    }
                } else {
                    let base_type = self.analyze_expr(base)?;
                    self.analyze_field_access(&base_type, field, *span)?
                }
            }
            Expr::Array { elements, span } => {
                if elements.is_empty() {
                    // The element type is an inference variable: the
                    // first append, an assignment, or another use
                    // that pins it binds it by unification. If
                    // nothing ever does, analysis ends with an error
                    // at this literal.
                    let elem = self.fresh_unknown(*span);
                    Type::Array(Box::new(elem))
                } else {
                let mut elem_type = None;
                for element in elements {
                    let ty = self.analyze_expr(element)?;
                    if ty == Type::Void {
                        return Err(self.error(
                            element.span(),
                            "Cannot use a void value.",
                            None,
                        ));
                    }
                    match &elem_type {
                        None => elem_type = Some(ty),
                        Some(first) => {
                            if !self.unify(first, &ty) {
                                return Err(self.error(
                                    element.span(),
                                    format!(
                                        "Array elements must all have the same type: expected {:?}, found {:?}.",
                                        self.apply(first),
                                        self.apply(&ty)
                                    ),
                                    None,
                                ));
                            }
                        }
                    }
                }
                Type::Array(Box::new(elem_type.unwrap()))
                }
            }
            Expr::Index {
                base, index, span, ..
            } => {
                let base_type = self.analyze_expr(base)?;
                let elem_type = match self.apply(&base_type) {
                    Type::Array(elem) => *elem,
                    Type::Unknown(_) => {
                        let result = self.fresh_derived_unknown();
                        self.deferred_checks.push(DeferredCheck::Index {
                            base: base_type.clone(),
                            result: result.clone(),
                            span: *span,
                        });
                        result
                    }
                    other => {
                        return Err(self.error(
                            *span,
                            format!("Cannot index a non-array value of type {:?}.", other),
                            Some("Indexing needs an array, e.g. a[0].".into()),
                        ));
                    }
                };
                let index_type = self.analyze_expr(index)?;
                self.require_type(&index_type, &Type::Int, index.span())?;
                elem_type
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
        // An enum name can never be a value name: `Screen.List`
        // must stay unambiguous next to field access. (A struct
        // name may still be a variable name; struct values are
        // written `Point { ... }`, which cannot be confused.)
        if self.enums.contains_key(&name.name) {
            return Err(self.error(
                name.span,
                format!(
                    "Cannot declare a variable named '{}': it is an enum name.",
                    name.name
                ),
                Some("Choose another variable name.".into()),
            ));
        }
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
        if self.scopes.len() == 1 {
            // A top-level variable is a global: actions read and write
            // it, so it cannot live in main's stack frame (each action
            // has its own frame, and the same slot offset there is a
            // different, uninitialized location). The backend stores
            // global slots in its global state array, like UI `state`.
            self.state_slots.insert(slot);
        }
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

    /// A fresh inference variable for an empty array literal at `span`.
    fn fresh_unknown(&mut self, span: Span) -> Type {
        self.fresh_unknown_with(
            span,
            "Cannot infer the element type of this empty array.".to_string(),
            "Append a value to it, e.g. append(xs, 1), or assign an array with elements, e.g. xs = [1]."
                .to_string(),
        )
    }

    /// An inference variable with its own origin message, reported
    /// when nothing pins it down (an unpinned generic type argument).
    fn fresh_unknown_with(&mut self, span: Span, message: String, hint: String) -> Type {
        let id = self.next_unknown;
        self.next_unknown += 1;
        self.unknown_origins
            .push((id, span, self.file_name.clone(), message, hint));
        Type::Unknown(id)
    }

    /// Replace every inference-pass hole in a signature type with a
    /// fresh main-pass inference variable carrying `message` as its
    /// origin error.
    fn freshen_holes(&mut self, ty: &Type, span: Span, message: String) -> Type {
        match ty {
            Type::Unknown(id) if *id == u32::MAX => self.fresh_unknown_with(
                span,
                message,
                "Pin it with a call site or a value of known type, or write the type arguments explicitly, e.g. Option<Int>.None."
                    .to_string(),
            ),
            Type::Array(elem) => {
                Type::Array(Box::new(self.freshen_holes(elem, span, message)))
            }
            Type::Enum(name, args) => Type::Enum(
                name.clone(),
                args.iter()
                    .map(|a| self.freshen_holes(a, span, message.clone()))
                    .collect(),
            ),
            Type::Function { params, ret } => Type::Function {
                params: params
                    .iter()
                    .map(|t| self.freshen_holes(t, span, message.clone()))
                    .collect(),
                ret: Box::new(self.freshen_holes(ret, span, message)),
            },
            other => other.clone(),
        }
    }

    /// An inference variable derived from another one (a field or
    /// element of a still-unknown value). No origin is recorded: if
    /// nothing binds it, the empty literal it came from is the error
    /// worth reporting.
    fn fresh_derived_unknown(&mut self) -> Type {
        let id = self.next_unknown;
        self.next_unknown += 1;
        Type::Unknown(id)
    }

    /// Substitute bound inference variables throughout a type.
    fn apply(&self, ty: &Type) -> Type {
        match ty {
            Type::Unknown(id) => match self.substitutions.get(id) {
                Some(bound) => self.apply(bound),
                None => ty.clone(),
            },
            Type::Array(elem) => Type::Array(Box::new(self.apply(elem))),
            Type::Enum(name, args) => Type::Enum(
                name.clone(),
                args.iter().map(|a| self.apply(a)).collect(),
            ),
            Type::Function { params, ret } => Type::Function {
                params: params.iter().map(|p| self.apply(p)).collect(),
                ret: Box::new(self.apply(ret)),
            },
            other => other.clone(),
        }
    }

    fn contains_unknown(ty: &Type) -> bool {
        match ty {
            Type::Unknown(_) => true,
            Type::Array(elem) => Self::contains_unknown(elem),
            Type::Enum(_, args) => args.iter().any(Self::contains_unknown),
            Type::Function { params, ret } => {
                params.iter().any(Self::contains_unknown) || Self::contains_unknown(ret)
            }
            _ => false,
        }
    }

    fn occurs(id: u32, ty: &Type) -> bool {
        match ty {
            Type::Unknown(other) => *other == id,
            Type::Array(elem) => Self::occurs(id, elem),
            Type::Enum(_, args) => args.iter().any(|a| Self::occurs(id, a)),
            Type::Function { params, ret } => {
                params.iter().any(|p| Self::occurs(id, p)) || Self::occurs(id, ret)
            }
            _ => false,
        }
    }

    /// Unify two types, binding inference variables as needed. This is
    /// how an empty array's element type gets pinned: `append(xs, 1)`
    /// unifies the element `Unknown` with `Int`, `xs = ["a"]` unifies
    /// `Array(Unknown)` with `Array(String)`, and so on. Returns false
    /// on a genuine mismatch (including binding a variable to a type
    /// containing itself, e.g. `append(xs, xs)`, or to Void).
    fn unify(&mut self, a: &Type, b: &Type) -> bool {
        let a = self.apply(a);
        let b = self.apply(b);
        match (&a, &b) {
            (Type::Unknown(id), Type::Unknown(other)) if id == other => true,
            (Type::Unknown(id), other) | (other, Type::Unknown(id)) => {
                if *other == Type::Void || Self::occurs(*id, other) {
                    false
                } else {
                    self.substitutions.insert(*id, other.clone());
                    true
                }
            }
            (Type::Array(x), Type::Array(y)) => self.unify(x, y),
            (Type::Enum(n1, a1), Type::Enum(n2, a2)) => {
                n1 == n2
                    && a1.len() == a2.len()
                    && a1.iter().zip(a2.iter()).all(|(x, y)| self.unify(x, y))
            }
            (
                Type::Function {
                    params: p1,
                    ret: r1,
                },
                Type::Function {
                    params: p2,
                    ret: r2,
                },
            ) => {
                p1.len() == p2.len()
                    && p1.iter().zip(p2.iter()).all(|(x, y)| self.unify(x, y))
                    && self.unify(r1, r2)
            }
            _ => a == b,
        }
    }

    /// Verify the deferred checks against the final bindings. Field
    /// and index checks can bind further variables (the field's type),
    /// which can settle other checks, so iterate to a fixpoint.
    fn resolve_deferred_checks(&mut self) -> Result<(), Diagnostic> {
        let checks = std::mem::take(&mut self.deferred_checks);
        for check in &checks {
            match check {
                DeferredCheck::OneOf {
                    ty,
                    allowed,
                    span,
                    message,
                } => {
                    let resolved = self.apply(ty);
                    if !Self::contains_unknown(&resolved) && !allowed.contains(&resolved) {
                        return Err(self.error(*span, message.clone(), None));
                    }
                }
                DeferredCheck::NotArrayOrVoid {
                    ty,
                    span,
                    array_message,
                    void_message,
                } => {
                    let resolved = self.apply(ty);
                    if matches!(resolved, Type::Array(_)) {
                        return Err(self.error(*span, array_message.clone(), None));
                    }
                    if resolved == Type::Void {
                        if let Some(message) = void_message {
                            return Err(self.error(*span, message.clone(), None));
                        }
                    }
                }
                DeferredCheck::ArrayOrString { ty, span } => {
                    let resolved = self.apply(ty);
                    if !Self::contains_unknown(&resolved)
                        && !matches!(resolved, Type::Array(_) | Type::String)
                    {
                        return Err(self.error(
                            *span,
                            format!("len() requires an array or a string, found {:?}.", resolved),
                            None,
                        ));
                    }
                }
                DeferredCheck::Field {
                    base,
                    field,
                    result,
                    span,
                } => {
                    let resolved = self.apply(base);
                    if Self::contains_unknown(&resolved) {
                        continue;
                    }
                    let fields = self.struct_fields(&resolved).ok_or_else(|| {
                        self.error(
                            *span,
                            "Field access requires a struct value.",
                            Some("Use '.' on a struct value, e.g. `point.x`.".into()),
                        )
                    })?;
                    let field_ty = fields
                        .iter()
                        .find(|(n, _)| n == field)
                        .map(|(_, t)| t.clone())
                        .ok_or_else(|| {
                            self.error(
                                *span,
                                format!(
                                    "Struct '{}' has no field '{}'.",
                                    match &resolved {
                                        Type::Struct(n) => n.clone(),
                                        _ => unreachable!(),
                                    },
                                    field
                                ),
                                None,
                            )
                        })?;
                    if !self.unify(result, &field_ty) {
                        return Err(self.type_error(*span, &field_ty, result));
                    }
                }
                DeferredCheck::Index { base, result, span } => {
                    let resolved = self.apply(base);
                    if Self::contains_unknown(&resolved) {
                        continue;
                    }
                    match &resolved {
                        Type::Array(elem) => {
                            if !self.unify(result, elem) {
                                return Err(self.type_error(*span, elem, result));
                            }
                        }
                        other => {
                            return Err(self.error(
                                *span,
                                format!("Cannot index a non-array value of type {:?}.", other),
                                Some("Indexing needs an array, e.g. a[0].".into()),
                            ));
                        }
                    }
                }
                DeferredCheck::NoArrayInside { ty, span, what } => {
                    let resolved = self.apply(ty);
                    if !Self::contains_unknown(&resolved) {
                        if let Some(diag) = self.no_array_inside_error(&resolved, *span, what) {
                            return Err(diag);
                        }
                    }
                }
                DeferredCheck::TextValue { ty, span } => {
                    let resolved = self.apply(ty);
                    if !Self::contains_unknown(&resolved) {
                        match &resolved {
                            Type::Int | Type::Float | Type::String | Type::Bool => {}
                            Type::Enum(_, _) => {
                                if let Some(diag) =
                                    self.no_array_inside_error(&resolved, *span, "text")
                                {
                                    return Err(diag);
                                }
                            }
                            other => {
                                return Err(self.error(
                                    *span,
                                    format!(
                                        "Text() expects Int, Float, String, Bool or an enum, found {:?}.",
                                        other
                                    ),
                                    None,
                                ));
                            }
                        }
                    }
                }
            }
        }
        // Field/index bindings above may have settled OneOf checks
        // that were still unknown on the first pass; re-run those.
        for check in &checks {
            if let DeferredCheck::OneOf {
                ty,
                allowed,
                span,
                message,
            } = check
            {
                let resolved = self.apply(ty);
                if !Self::contains_unknown(&resolved) && !allowed.contains(&resolved) {
                    return Err(self.error(*span, message.clone(), None));
                }
            }
            if let DeferredCheck::NotArrayOrVoid {
                ty,
                span,
                array_message,
                ..
            } = check
            {
                let resolved = self.apply(ty);
                if matches!(resolved, Type::Array(_)) {
                    return Err(self.error(*span, array_message.clone(), None));
                }
            }
            if let DeferredCheck::ArrayOrString { ty, span } = check {
                let resolved = self.apply(ty);
                if !Self::contains_unknown(&resolved)
                    && !matches!(resolved, Type::Array(_) | Type::String)
                {
                    return Err(self.error(
                        *span,
                        format!("len() requires an array or a string, found {:?}.", resolved),
                        None,
                    ));
                }
            }
            if let DeferredCheck::NoArrayInside { ty, span, what } = check {
                let resolved = self.apply(ty);
                if !Self::contains_unknown(&resolved) {
                    if let Some(diag) = self.no_array_inside_error(&resolved, *span, what) {
                        return Err(diag);
                    }
                }
            }
            if let DeferredCheck::TextValue { ty, span } = check {
                let resolved = self.apply(ty);
                if !Self::contains_unknown(&resolved) {
                    match &resolved {
                        Type::Int | Type::Float | Type::String | Type::Bool => {}
                        Type::Enum(_, _) => {
                            if let Some(diag) =
                                self.no_array_inside_error(&resolved, *span, "text")
                            {
                                return Err(diag);
                            }
                        }
                        other => {
                            return Err(self.error(
                                *span,
                                format!(
                                    "Text() expects Int, Float, String, Bool or an enum, found {:?}.",
                                    other
                                ),
                                None,
                            ));
                        }
                    }
                }
            }
        }
        Ok(())
    }

    fn require_type(
        &mut self,
        actual: &Type,
        expected: &Type,
        span: Span,
    ) -> Result<(), Diagnostic> {
        if !self.unify(actual, expected) {
            return Err(self.type_error(span, expected, actual));
        }
        Ok(())
    }

    fn type_error(&self, span: Span, expected: &Type, actual: &Type) -> Diagnostic {
        self.error(
            span,
            format!(
                "Type mismatch: expected {:?}, found {:?}.",
                self.apply(expected),
                self.apply(actual)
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
    /// Set when a parameter appears directly as an operand of `+`
    /// (through nested `+`/`-`/unary only — not through a field, index or
    /// literal, whose value is not the parameter itself). Such a
    /// parameter is used arithmetically, so a numeric call site may pin
    /// it; unlike `numeric`, it does not force an Int default in
    /// `solve`, because `+` also concatenates strings.
    additive: Vec<bool>,
    /// Set when a parameter is indexed (`arr[i]`) or assigned through an
    /// index (`arr[i] = v`): it must be an array. If no constraint pins
    /// down the element type, `solve` reports that instead of guessing.
    is_array: Vec<bool>,
    allow_call_constraints: Vec<bool>,
    /// (action name, overload index, parameter index) -> union-find id.
    /// Overloads of one name are separate entries: each definition's
    /// parameters are inferred independently, and call sites pick one.
    ids: HashMap<(String, usize, usize), usize>,
    /// Parameter names, for error messages that name the parameter.
    param_names: HashMap<(String, usize, usize), String>,
    constraints: Vec<(usize, Type, Span)>,
    conflicts: Vec<(Type, Type, Span)>,
}

impl Inference {
    fn add_param(&mut self, action: &str, overload: usize, index: usize, name: &str) {
        let id = self.parent.len();
        self.parent.push(id);
        self.ty.push(None);
        self.numeric.push(false);
        self.additive.push(false);
        self.is_array.push(false);
        self.allow_call_constraints.push(false);
        self.ids
            .insert((action.to_string(), overload, index), id);
        self.param_names.insert(
            (action.to_string(), overload, index),
            name.to_string(),
        );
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
        // Partial types merge: Result<String, ?> linked with
        // Result<?, String> is Result<String, String>.
        let merged = match (&self.ty[ra], &self.ty[rb]) {
            (Some(a), Some(b)) => match merge_partial(a, b) {
                Some(merged) => Some(merged),
                None => {
                    self.conflicts
                        .push((a.clone(), b.clone(), Span::new(0, 0, 1, 1)));
                    Some(a.clone())
                }
            },
            (Some(a), None) => Some(a.clone()),
            (None, b) => b.clone(),
        };
        self.parent[rb] = ra;
        self.numeric[ra] |= self.numeric[rb];
        self.additive[ra] |= self.additive[rb];
        self.is_array[ra] |= self.is_array[rb];
        self.allow_call_constraints[ra] |= self.allow_call_constraints[rb];
        self.ty[ra] = merged;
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

    fn mark_additive(&mut self, id: usize) {
        let root = self.find(id);
        self.additive[root] = true;
    }

    fn mark_array(&mut self, id: usize) {
        let root = self.find(id);
        self.is_array[root] = true;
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
            match &self.ty[root] {
                Some(existing) => match merge_partial(existing, &ty) {
                    Some(merged) => self.ty[root] = Some(merged),
                    None => {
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
                },
                None => self.ty[root] = Some(ty),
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
        for i in 0..self.parent.len() {
            let root = self.find(i);
            if !self.is_array[root] {
                continue;
            }
            match &self.ty[root] {
                Some(Type::Array(_)) => {}
                Some(other) => {
                    return Err(Diagnostic::error(
                        "Semantic Error",
                        "<inference>",
                        Span::new(0, 0, 1, 1),
                        format!(
                            "Action parameter is used both as an array and as {:?}.",
                            other
                        ),
                        Some("Use separate actions for different parameter types.".into()),
                    ));
                }
                None => {
                    // The parameter is indexed, but nothing pins down its
                    // element type, so there is no honest default to pick.
                    // Collect first: the closure below calls self.find,
                    // which needs unique access to self.
                    let ids: Vec<((String, usize, usize), usize)> = self
                        .ids
                        .iter()
                        .map(|(k, v)| (k.clone(), *v))
                        .collect();
                    let (action, name) = ids
                        .iter()
                        .find(|(_, id)| self.find(*id) == root)
                        .map(|((action, overload, index), _)| {
                            let name = self
                                .param_names
                                .get(&(action.clone(), *overload, *index))
                                .cloned()
                                .unwrap_or_else(|| format!("parameter {}", index + 1));
                            (action.clone(), name)
                        })
                        .unwrap_or_else(|| ("<unknown>".to_string(), "parameter 1".to_string()));
                    return Err(Diagnostic::error(
                        "Semantic Error",
                        "<inference>",
                        Span::new(0, 0, 1, 1),
                        format!(
                            "Cannot infer the element type of array parameter '{}' of action '{}'.",
                            name, action
                        ),
                        Some(
                            "Pass an array literal (e.g. [1, 2, 3]) or a variable with a known element type at the call site."
                                .into(),
                        ),
                    ));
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
        // Fold every pending constraint through the partial merge,
        // so Result<String, ?> and Result<?, String> evidence
        // together read as Result<String, String>. Incompatible
        // evidence keeps the first type; solve() reports it.
        let mut current = self.ty[root].clone();
        for (cid, ty, _) in &self.constraints {
            if self.root_of(*cid) == root {
                current = match current {
                    None => Some(ty.clone()),
                    Some(existing) => Some(merge_partial(&existing, ty).unwrap_or(existing)),
                };
            }
        }
        current
    }
}

struct InferCtx<'a> {
    action: &'a str,
    /// The file the walked statement came from, so a call-site error
    /// names the real file instead of `<inference>`.
    file: String,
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
    /// Enum declarations, for resolving an enum value's type
    /// (`Screen.List`) while inferring parameters.
    enums: &'a HashMap<String, EnumDef>,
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
            Stmt::Import { .. } | Stmt::StructDecl { .. } | Stmt::EnumDecl { .. } => {}
            Stmt::Match { target, arms, .. } => {
                self.walk_expr(target);
                // A parameter matched directly, whose patterns name
                // variants of exactly one enum, is that enum: the
                // variant set pins the type even with no call site
                // evidence. Ambiguous variant sets pin nothing; the
                // main pass then reports the unpinned target.
                if let Some(id) = variable_param(target).and_then(|n| self.param_id(n)) {
                    let mut candidates: Vec<&String> = Vec::new();
                    for (name, def) in self.enums.iter() {
                        let fits = arms.iter().all(|arm| match &arm.pattern {
                            Pattern::Wildcard { .. } => true,
                            Pattern::Variant {
                                qualifier, name: variant, ..
                            } => {
                                qualifier
                                    .as_ref()
                                    .map_or(true, |q| &q.name == name)
                                    && def.payload_of(&variant.name).is_some()
                            }
                        });
                        if fits {
                            candidates.push(name);
                        }
                    }
                    if candidates.len() == 1 {
                        // A generic candidate pins the enum name with
                        // hole arguments; call sites fill them in.
                        let argc = self
                            .enums
                            .get(candidates[0])
                            .map(|d| d.type_params.len())
                            .unwrap_or(0);
                        let ty = Type::Enum(candidates[0].clone(), vec![HOLE; argc]);
                        self.solver.constrain(id, ty, target.span());
                    }
                }
                // Payload bindings are in scope in their arm, with
                // the payload types, so a call passing a binding (or
                // arithmetic on it) infers from the right type. The
                // target's enum comes from its simple type, or from
                // the single candidate the patterns pinned above.
                let target_enum = match self.simple_type(target) {
                    Some(Type::Enum(name, args)) => Some((name, args)),
                    _ => {
                        if let Some(id) =
                            variable_param(target).and_then(|n| self.param_id(n))
                        {
                            match self.solver.current_type(id) {
                                Some(Type::Enum(name, args)) => Some((name, args)),
                                _ => None,
                            }
                        } else {
                            None
                        }
                    }
                };
                for arm in arms {
                    let mut inserted: Vec<(String, Option<Type>)> = Vec::new();
                    if let (Some((enum_name, type_args)), Pattern::Variant { name, bindings, .. }) =
                        (&target_enum, &arm.pattern)
                    {
                        if let Some(payload) = self
                            .enums
                            .get(enum_name)
                            .and_then(|def| def.payload_for(&name.name, type_args))
                        {
                            for (binding, ty) in bindings.iter().zip(payload.iter()) {
                                if binding.name != "_" {
                                    let old =
                                        self.scope.insert(binding.name.clone(), ty.clone());
                                    inserted.push((binding.name.clone(), old));
                                }
                            }
                        }
                    }
                    for s in &arm.body.statements {
                        self.walk_stmt(s);
                    }
                    for (name, old) in inserted {
                        match old {
                            Some(ty) => {
                                self.scope.insert(name, ty);
                            }
                            None => {
                                self.scope.remove(&name);
                            }
                        }
                    }
                }
            }
            Stmt::Let { name, value, .. }
            | Stmt::Var { name, value, .. }
            | Stmt::Const { name, value, .. } => {
                self.walk_expr(value);
                match self.simple_type(value) {
                    Some(t) => {
                        self.scope.insert(name.name.clone(), t);
                    }
                    None => {
                        // The local's type is not simple-known, but it
                        // still shadows a top-level variable of the
                        // same name: without this, `var s = delta /
                        // maxv` inside an action read the top-level
                        // `s` ([Int]) and poisoned overload choice.
                        self.scope.remove(&name.name);
                    }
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
                    Expr::Index { base, index, .. } => {
                        // `a[i] = v`: the index must be Int, and the value
                        // pins down the array's element type.
                        self.walk_expr(index);
                        if let Some(id) = variable_param(index).and_then(|n| self.param_id(n)) {
                            self.solver.constrain(id, Type::Int, index.span());
                        }
                        if let Expr::Variable { name } = base.as_ref() {
                            if let Some(id) = self.param_id(&name.name) {
                                self.solver.mark_array(id);
                                if let Some(t) = self.simple_type(value) {
                                    self.solver.constrain(
                                        id,
                                        Type::Array(Box::new(t)),
                                        name.span,
                                    );
                                }
                            }
                        }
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
            Stmt::For {
                item,
                index,
                iterable,
                body,
                ..
            } => {
                self.walk_expr(iterable);
                // Iterating a parameter pins it as an array, like
                // indexing it does; the item then has the element
                // type when that is already known.
                if let Expr::Variable { name } = iterable {
                    if let Some(id) = self.param_id(&name.name) {
                        self.solver.mark_array(id);
                    }
                }
                if let Some(Type::Array(elem)) = self.simple_type(iterable) {
                    self.scope.insert(item.name.clone(), *elem);
                }
                if let Some(index) = index {
                    self.scope.insert(index.name.clone(), Type::Int);
                }
                for s in &body.statements {
                    self.walk_stmt(s);
                }
            }
            Stmt::Break { .. } | Stmt::Continue { .. } => {}
            Stmt::Return { value, .. } => {
                // A return expression constrains the parameters it uses, just
                // like any other expression (e.g. `return a + b`).
                if let Some(expr) = value {
                    self.walk_expr(expr);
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
            UiComponent::Text { value, props, .. } => {
                self.walk_expr(value);
                for prop in props {
                    for arg in &prop.args {
                        self.walk_expr(arg);
                    }
                }
            }
            UiComponent::Image { source: value, .. } => {
                self.walk_expr(value);
            }
            UiComponent::Button {
                label,
                handler,
                props,
                ..
            } => {
                self.walk_expr(label);
                for prop in props {
                    for arg in &prop.args {
                        self.walk_expr(arg);
                    }
                }
                if let Some(h) = handler {
                    for s in &h.body.statements {
                        self.walk_stmt(s);
                    }
                }
            }
            UiComponent::TextField { bound, handler, .. } => {
                self.walk_expr(bound);
                if let Some(h) = handler {
                    for s in &h.body.statements {
                        self.walk_stmt(s);
                    }
                }
            }
            UiComponent::Checkbox {
                label,
                bound,
                handler,
                ..
            } => {
                if let Some(label) = label {
                    self.walk_expr(label);
                }
                self.walk_expr(bound);
                if let Some(h) = handler {
                    for s in &h.body.statements {
                        self.walk_stmt(s);
                    }
                }
            }
            UiComponent::Spacer { .. } | UiComponent::Divider { .. } => {}
            UiComponent::ForEach { items, template, .. } => {
                self.walk_expr(items);
                for item in template {
                    self.walk_ui_item(item);
                }
            }
            UiComponent::If {
                cond,
                then_items,
                else_items,
                ..
            } => {
                self.walk_expr(cond);
                for item in then_items.iter().chain(else_items.iter()) {
                    self.walk_ui_item(item);
                }
            }
            UiComponent::Tabs { bound, labels, .. } => {
                self.walk_expr(bound);
                self.walk_expr(labels);
            }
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
                    // Mark parameters used directly as `+` operands as
                    // additive. Unlike `add_param_ids` (which recurses
                    // through fields, so `a.x + b.x` marks `a` and `b`),
                    // only direct operands count: the added value of
                    // `a.x` is an Int field, not the struct parameter.
                    for id in self
                        .add_operand_ids(left)
                        .into_iter()
                        .chain(self.add_operand_ids(right))
                    {
                        self.solver.mark_additive(id);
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
                if callee.name == "print" || callee.name == "assert" || callee.name == "len" || callee.name == "append" || callee.name == "remove_at" || callee.name == "save_text" || callee.name == "load_text" || callee.name == "split" || callee.name == "now" || callee.name == "today" || callee.name == "format_datetime" || callee.name == "json_escape" || callee.name == "json_has" || callee.name == "json_get_string" || callee.name == "json_get_int" || callee.name == "json_get_float" || callee.name == "json_get_bool" || callee.name == "http_get" || callee.name == "http_post" || callee.name == "http_get_headers" || callee.name == "http_post_headers" || callee.name == "http_status" || callee.name == "substring" || callee.name == "char_at" || callee.name == "to_string" || callee.name == "parse_int" || callee.name == "parse_float" || callee.name == "args" || callee.name == "exit" || callee.name == "eprint" {
                    // append/remove_at on a parameter pin it as an
                    // array (of the appended value's type), so an
                    // action that only appends to its parameter still
                    // gets an array signature — which is also what
                    // lets a call with a still-empty array bind that
                    // array's element type in the main pass.
                    // Passing a parameter straight to an HTTP
                    // builtin pins its type (url/body are String,
                    // headers is [String]), so a wrapper action
                    // around http_get_headers still gets a signature.
                    if matches!(
                        callee.name.as_str(),
                        "http_get" | "http_post" | "http_get_headers" | "http_post_headers"
                    ) {
                        for (i, arg) in args.iter().enumerate() {
                            let is_headers = (callee.name == "http_get_headers" && i == 1)
                                || (callee.name == "http_post_headers" && i == 2);
                            if let Some(id) =
                                variable_param(arg).and_then(|n| self.param_id(n))
                            {
                                let ty = if is_headers {
                                    Type::Array(Box::new(Type::String))
                                } else {
                                    Type::String
                                };
                                self.solver.constrain(id, ty, arg.span());
                            }
                        }
                    }
                    // The fixed-signature foundation builtins pin a
                    // parameter passed straight to them (substring's
                    // text is a String, its start/length are Ints, and
                    // so on), so a wrapper action still gets a
                    // signature. to_string accepts Int/Float/Bool, so
                    // it pins nothing.
                    let foundation_params: &[Type] = match callee.name.as_str() {
                        "substring" => &[Type::String, Type::Int, Type::Int],
                        "char_at" => &[Type::String, Type::Int],
                        "parse_int" | "parse_float" => &[Type::String],
                        "exit" => &[Type::Int],
                        _ => &[],
                    };
                    for (i, ty) in foundation_params.iter().enumerate() {
                        if let Some(arg) = args.get(i) {
                            if let Some(id) =
                                variable_param(arg).and_then(|n| self.param_id(n))
                            {
                                self.solver.constrain(id, ty.clone(), arg.span());
                            }
                        }
                    }
                    if (callee.name == "append" || callee.name == "remove_at") && args.len() == 2 {
                        if let Some(id) = variable_param(&args[0]).and_then(|n| self.param_id(n)) {
                            self.solver.mark_array(id);
                            if callee.name == "append" {
                                if let Some(t) = self.simple_type(&args[1]) {
                                    self.solver.constrain(
                                        id,
                                        Type::Array(Box::new(t)),
                                        args[0].span(),
                                    );
                                }
                            }
                        }
                    }
                    return;
                }
                // Record the call site (once) for the unresolved check.
                if !self.resolver.calls.iter().any(|(s, _, _, _, _)| s == span) {
                    let is_variable = self.scope.contains_key(&callee.name)
                        || self.params.iter().any(|p| p.name == callee.name);
                    self.resolver.calls.push((
                        *span,
                        callee.name.clone(),
                        args.len(),
                        self.file.clone(),
                        is_variable,
                    ));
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
                            // Partial types are compatible when they
                            // merge (Result.Ok(x) against a parameter
                            // pinned Result<?, String>); an exact
                            // match outscores a partial one.
                            if at == kt {
                                score += 2;
                            } else if merge_partial(at, kt).is_some() {
                                score += 1;
                            } else {
                                ok = false;
                                break;
                            }
                        }
                    }
                    if ok {
                        candidates.push((oi, score));
                    }
                }
                if !arity_matches {
                    self.resolver.error = Some(Diagnostic::error(
                        "Semantic Error",
                        &self.file,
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
                        &self.file,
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
                let target = if winners.len() == 1 {
                    winners[0]
                } else if self.resolver.tie_break {
                    // Tied, and the fixpoint has stalled: try to break
                    // the tie by definition order (see tie_break_target).
                    // If it refuses, the unresolved check reports it.
                    match self.tie_break_target(
                        &callee.name,
                        &candidates,
                        &overloads,
                        &arg_types,
                    ) {
                        Some(t) => t,
                        None => return,
                    }
                } else {
                    // Tied: a later pass may pin a parameter and break it;
                    // if it never breaks, the unresolved check reports it.
                    return;
                };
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
            Expr::EnumLit { args, .. } => {
                for arg in args {
                    self.walk_expr(arg);
                }
            }
            Expr::Field { base, .. } => {
                // `Screen.List` is an enum value, not a read of a
                // variable named Screen.
                let is_enum_value = matches!(base.as_ref(), Expr::Variable { name }
                    if self.enums.contains_key(&name.name)
                        && self.param_id(&name.name).is_none()
                        && !self.scope.contains_key(&name.name));
                if !is_enum_value {
                    self.walk_expr(base);
                }
            }
            Expr::Index { base, index, .. } => {
                // `a[i]`: the base is an array, the index is an Int.
                self.walk_expr(base);
                self.walk_expr(index);
                if let Some(id) = variable_param(index).and_then(|n| self.param_id(n)) {
                    self.solver.constrain(id, Type::Int, index.span());
                }
                if let Expr::Variable { name } = base.as_ref() {
                    if let Some(id) = self.param_id(&name.name) {
                        self.solver.mark_array(id);
                    }
                }
            }
            Expr::Array { elements, .. } => {
                for element in elements {
                    self.walk_expr(element);
                }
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
            Expr::Array { elements, .. } => {
                for element in elements {
                    ids.extend(self.add_param_ids(element));
                }
            }
            Expr::Index { base, index, .. } => {
                ids.extend(self.add_param_ids(base));
                ids.extend(self.add_param_ids(index));
            }
            _ => {}
        }
        ids
    }

    /// Parameter ids appearing directly as operands of an `Add`, through
    /// nested `+`/`-`/unary only — not through a field, index, literal
    /// or call, whose value is not the parameter itself. Used to mark
    /// parameters as additive: `a.x + b.x` must not mark `a` and `b`,
    /// because the added values are their Int fields.
    fn add_operand_ids(&self, expr: &Expr) -> Vec<usize> {
        let mut ids = Vec::new();
        match expr {
            Expr::Variable { name } => {
                if let Some(id) = self.param_id(&name.name) {
                    ids.push(id);
                }
            }
            Expr::Binary { left, right, .. } => {
                ids.extend(self.add_operand_ids(left));
                ids.extend(self.add_operand_ids(right));
            }
            Expr::Unary { expr, .. } => ids.extend(self.add_operand_ids(expr)),
            _ => {}
        }
        ids
    }

    /// Break a tied overload call by definition order (the first tied
    /// candidate wins), once the fixpoint has stalled. Returns the winner
    /// index, or None when the tie must stay unresolved.
    ///
    /// Guard: every argument type must be known and numeric (Int/Float),
    /// and among the tied candidates the numeric ones — every parameter
    /// unpinned and used numerically or additively by the body, with the
    /// same linked-ness — must share one profile, so the call-site types
    /// are what splits them. A tied overload whose parameters the body
    /// never uses numerically (e.g. the Point overload in demo 07, or a
    /// body that only prints its parameter) is not in contention for a
    /// numeric call and is left alone. Pinning the winner lets later
    /// passes resolve the other calls (their arguments now exclude the
    /// winner), and a caller that only ever uses one side leaves the
    /// other overload unpinned and dead. Anything else stays ambiguous:
    /// in particular two overloads whose bodies only print their
    /// parameter are never broken this way, and a String or struct
    /// argument cannot pin a parameter the body uses numerically.
    ///
    /// The choice is arbitrary but deterministic (definition order).
    /// Two overloads with identical profiles but different bodies (e.g.
    /// `a + b` vs `a - b`) are interchangeable by type, so first-wins
    /// is the honest rule; a program that needs a specific one should
    /// pin a parameter in the body.
    fn tie_break_target(
        &mut self,
        callee: &str,
        candidates: &[(usize, usize)],
        overloads: &[Vec<usize>],
        arg_types: &[Option<Type>],
    ) -> Option<usize> {
        // The call-site types are the only evidence that can split the
        // tie, so every argument type must be known and numeric.
        if arg_types.iter().any(|t| t.is_none()) {
            return None;
        }
        if !arg_types
            .iter()
            .all(|t| matches!(t, Some(Type::Int | Type::Float)))
        {
            return None;
        }
        // Of the tied candidates, only the numeric ones are in contention
        // for a numeric call, and they must share one profile: every
        // parameter unpinned and numeric, with the same partition of
        // positions by union-find root (linked-ness).
        let mut numeric: Vec<usize> = Vec::new();
        let mut first_groups: Vec<Vec<usize>> = Vec::new();
        for (oi, _) in candidates {
            let params = &overloads[*oi];
            let mut groups: Vec<Vec<usize>> = Vec::new();
            let mut is_numeric = true;
            for (i, id) in params.iter().enumerate() {
                let root = self.solver.root_of(*id);
                // Unpinned and used numerically (`-`, `*`, comparisons)
                // or additively (a direct `+` operand) by the body.
                if self.solver.current_type(*id).is_some()
                    || !(self.solver.numeric[root] || self.solver.additive[root])
                {
                    is_numeric = false;
                    break;
                }
                if let Some(g) = groups.iter_mut().find(|g: &&mut Vec<usize>| {
                    self.solver.root_of(params[g[0]]) == root
                }) {
                    g.push(i);
                } else {
                    groups.push(vec![i]);
                }
            }
            if !is_numeric {
                continue;
            }
            if numeric.is_empty() {
                first_groups = groups;
            } else if groups != first_groups {
                return None;
            }
            numeric.push(*oi);
        }
        if numeric.is_empty() {
            return None;
        }
        // Within one linked group of parameters, the call's argument
        // types must agree: pinning a group to both Int and Float would
        // only trade the ambiguity error for a solver conflict.
        for group in &first_groups {
            let first_ty = arg_types[group[0]].as_ref().unwrap();
            for &i in &group[1..] {
                if arg_types[i].as_ref().unwrap() != first_ty {
                    return None;
                }
            }
        }
        let winner = numeric[0];
        for oi in &numeric[1..] {
            self.resolver
                .tie_break_losers
                .insert((callee.to_string(), *oi));
        }
        Some(winner)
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
                let merged = merge_partial(&l, &r)?;
                match op {
                    BinaryOp::Add
                    | BinaryOp::Sub
                    | BinaryOp::Mul
                    | BinaryOp::Div
                    | BinaryOp::Mod => Some(merged),
                    _ => Some(Type::Bool),
                }
            }
            Expr::StructLit { name, .. } => Some(Type::Struct(name.name.clone())),
            Expr::EnumLit {
                enum_name,
                type_args,
                variant,
                args,
                ..
            } => {
                let arg_types: Vec<Option<Type>> =
                    args.iter().map(|a| self.simple_type(a)).collect();
                simple_enum_type(
                    &enum_name.name,
                    &variant.name,
                    type_args,
                    &arg_types,
                    self.structs,
                    self.enums,
                )
            }
            Expr::Field { base, field, .. } => {
                if let Expr::Variable { name } = base.as_ref() {
                    if self.enums.contains_key(&name.name)
                        && self.param_id(&name.name).is_none()
                        && !self.scope.contains_key(&name.name)
                    {
                        return simple_enum_type(
                            &name.name,
                            &field.name,
                            &[],
                            &[],
                            self.structs,
                            self.enums,
                        );
                    }
                }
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
            Expr::Array { elements, .. } => {
                let mut elem_type: Option<Type> = None;
                for element in elements {
                    let ty = self.simple_type(element)?;
                    elem_type = Some(match elem_type {
                        None => ty,
                        Some(first) => merge_partial(&first, &ty)?,
                    });
                }
                elem_type.map(|t| Type::Array(Box::new(t)))
            }
            Expr::Index { base, .. } => match self.simple_type(base)? {
                Type::Array(elem) => Some(*elem),
                _ => None,
            },
            Expr::Call { callee, .. } => match callee.name.as_str() {
                "len" | "now" | "json_get_int" | "http_status" | "parse_int" => Some(Type::Int),
                "load_text" | "today" | "format_datetime" | "json_escape" | "json_get_string"
                | "http_get" | "http_post" | "http_get_headers" | "http_post_headers"
                | "substring" | "char_at" | "to_string" => {
                    Some(Type::String)
                }
                "json_has" | "json_get_bool" => Some(Type::Bool),
                "json_get_float" | "parse_float" => Some(Type::Float),
                "split" | "args" => Some(Type::Array(Box::new(Type::String))),
                _ => None,
            },
        }
    }
}

/// Types of the top-level variables, computed in program order. The
/// inference walker seeds its scope with these, so a call argument that is
/// a top-level variable (or an expression over one) has a known type.
fn infer_top_scope(
    program: &Program,
    structs: &HashMap<String, StructDef>,
    enums: &HashMap<String, EnumDef>,
) -> HashMap<String, Type> {
    let mut scope = HashMap::new();
    // Simple action return types (`return todos` where the local is an
    // array literal), so `state todos = load_todos()` seeds the scope
    // and call sites passing `todos` pin array element types.
    let action_returns = simple_action_returns(program, structs, enums);
    let value_type = |value: &Expr, scope: &HashMap<String, Type>| {
        simple_expr_type(value, scope, structs, enums).or_else(|| match value {
            Expr::Call { callee, .. } => action_returns.get(&callee.name).cloned(),
            _ => None,
        })
    };
    for stmt in &program.statements {
        match stmt {
            Stmt::Let { name, value, .. }
            | Stmt::Var { name, value, .. }
            | Stmt::Const { name, value, .. } => {
                if let Some(t) = value_type(value, &scope) {
                    scope.insert(name.name.clone(), t);
                }
            }
            Stmt::UiApp { app, .. } => {
                for state in &app.states {
                    if let Some(t) = value_type(&state.value, &scope) {
                        scope.insert(state.name.name.clone(), t);
                    }
                }
            }
            _ => {}
        }
    }
    scope
}

/// Return types of single-definition actions whose valued returns all
/// have the same simple type (locals seeded from simple initializers).
/// Used only to seed inference scope; the real return inference runs
/// later and remains authoritative.
fn simple_action_returns(
    program: &Program,
    structs: &HashMap<String, StructDef>,
    enums: &HashMap<String, EnumDef>,
) -> HashMap<String, Type> {
    let mut counts: HashMap<String, usize> = HashMap::new();
    for stmt in &program.statements {
        if let Stmt::Action { name, .. } = stmt {
            *counts.entry(name.name.clone()).or_insert(0) += 1;
        }
    }
    let mut returns = HashMap::new();
    for stmt in &program.statements {
        let Stmt::Action { name, body, .. } = stmt else {
            continue;
        };
        if counts.get(&name.name).copied().unwrap_or(0) != 1 {
            continue;
        }
        let mut scope = HashMap::new();
        let mut found: Option<Type> = None;
        let mut ok = true;
        fn scan(
            stmts: &[Stmt],
            scope: &mut HashMap<String, Type>,
            structs: &HashMap<String, StructDef>,
            enums: &HashMap<String, EnumDef>,
            found: &mut Option<Type>,
            ok: &mut bool,
        ) {
            for stmt in stmts {
                match stmt {
                    Stmt::Let { name, value, .. }
                    | Stmt::Var { name, value, .. }
                    | Stmt::Const { name, value, .. } => {
                        if let Some(t) = simple_expr_type(value, scope, structs, enums) {
                            scope.insert(name.name.clone(), t);
                        }
                    }
                    Stmt::Return { value: Some(expr), .. } => {
                        match simple_expr_type(expr, scope, structs, enums) {
                            // Partial returns merge: Ok on one path,
                            // Err on another.
                            Some(t) => match found {
                                None => *found = Some(t),
                                Some(prev) => match merge_partial(prev, &t) {
                                    Some(merged) => *found = Some(merged),
                                    None => *ok = false,
                                },
                            },
                            None => *ok = false,
                        }
                    }
                    Stmt::If {
                        then_branch,
                        else_branch,
                        ..
                    } => {
                        scan(&then_branch.statements, scope, structs, enums, found, ok);
                        if let Some(else_branch) = else_branch {
                            scan(&else_branch.statements, scope, structs, enums, found, ok);
                        }
                    }
                    Stmt::While { body, .. } | Stmt::Repeat { body, .. } => {
                        scan(&body.statements, scope, structs, enums, found, ok);
                    }
                    Stmt::For {
                        item,
                        index,
                        iterable,
                        body,
                        ..
                    } => {
                        if let Some(Type::Array(elem)) =
                            simple_expr_type(iterable, scope, structs, enums)
                        {
                            scope.insert(item.name.clone(), *elem);
                        }
                        if let Some(index) = index {
                            scope.insert(index.name.clone(), Type::Int);
                        }
                        scan(&body.statements, scope, structs, enums, found, ok);
                    }
                    Stmt::Match { target, arms, .. } => {
                        let target_enum = match simple_expr_type(target, scope, structs, enums) {
                            Some(Type::Enum(name, args)) => Some((name, args)),
                            _ => None,
                        };
                        for arm in arms {
                            let mut inserted: Vec<(String, Option<Type>)> = Vec::new();
                            if let (Some((enum_name, type_args)), Pattern::Variant { name, bindings, .. }) =
                                (&target_enum, &arm.pattern)
                            {
                                if let Some(payload) = enums
                                    .get(enum_name)
                                    .and_then(|def| def.payload_for(&name.name, type_args))
                                {
                                    for (binding, ty) in bindings.iter().zip(payload.iter()) {
                                        if binding.name != "_" {
                                            let old = scope
                                                .insert(binding.name.clone(), ty.clone());
                                            inserted.push((binding.name.clone(), old));
                                        }
                                    }
                                }
                            }
                            scan(&arm.body.statements, scope, structs, enums, found, ok);
                            for (name, old) in inserted {
                                match old {
                                    Some(ty) => {
                                        scope.insert(name, ty);
                                    }
                                    None => {
                                        scope.remove(&name);
                                    }
                                }
                            }
                        }
                    }
                    _ => {}
                }
            }
        }
        scan(&body.statements, &mut scope, structs, enums, &mut found, &mut ok);
        if ok {
            if let Some(t) = found {
                returns.insert(name.name.clone(), t);
            }
        }
    }
    returns
}

/// The type of a simple expression, if it can be known without inference:
/// literals, variables already in scope, and same-typed binary operations.
/// Calls have no value on this branch (all actions are void), so they
/// contribute nothing.
fn simple_expr_type(
    expr: &Expr,
    scope: &HashMap<String, Type>,
    structs: &HashMap<String, StructDef>,
    enums: &HashMap<String, EnumDef>,
) -> Option<Type> {
    match expr {
        Expr::Literal { lit, .. } => Some(match lit {
            Literal::Int(_) => Type::Int,
            Literal::Float(_) => Type::Float,
            Literal::Str(_) => Type::String,
            Literal::Bool(_) => Type::Bool,
        }),
        Expr::Variable { name } => scope.get(&name.name).cloned(),
        Expr::Unary { op, expr, .. } => simple_expr_type(expr, scope, structs, enums).map(|t| match op {
            UnaryOp::Not => Type::Bool,
            UnaryOp::Negate => t,
        }),
        Expr::Binary {
            left, op, right, ..
        } => {
            let l = simple_expr_type(left, scope, structs, enums)?;
            let r = simple_expr_type(right, scope, structs, enums)?;
            let merged = merge_partial(&l, &r)?;
            match op {
                BinaryOp::Add
                | BinaryOp::Sub
                | BinaryOp::Mul
                | BinaryOp::Div
                | BinaryOp::Mod => Some(merged),
                _ => Some(Type::Bool),
            }
        }
        Expr::StructLit { name, .. } => Some(Type::Struct(name.name.clone())),
        Expr::EnumLit {
            enum_name,
            type_args,
            variant,
            args,
            ..
        } => {
            let arg_types: Vec<Option<Type>> = args
                .iter()
                .map(|a| simple_expr_type(a, scope, structs, enums))
                .collect();
            simple_enum_type(
                &enum_name.name,
                &variant.name,
                type_args,
                &arg_types,
                structs,
                enums,
            )
        }
        Expr::Field { base, field, .. } => {
            if let Expr::Variable { name } = base.as_ref() {
                if enums.contains_key(&name.name) && !scope.contains_key(&name.name) {
                    return simple_enum_type(
                        &name.name,
                        &field.name,
                        &[],
                        &[],
                        structs,
                        enums,
                    );
                }
            }
            let base_ty = simple_expr_type(base, scope, structs, enums)?;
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
        Expr::Array { elements, .. } => {
            let mut elem_type: Option<Type> = None;
            for element in elements {
                let ty = simple_expr_type(element, scope, structs, enums)?;
                elem_type = Some(match elem_type {
                    None => ty,
                    Some(first) => merge_partial(&first, &ty)?,
                });
            }
            elem_type.map(|t| Type::Array(Box::new(t)))
        }
        Expr::Index { base, .. } => match simple_expr_type(base, scope, structs, enums)? {
            Type::Array(elem) => Some(*elem),
            _ => None,
        },
        Expr::Call { callee, .. } => match callee.name.as_str() {
            "len" | "now" | "json_get_int" | "http_status" | "parse_int" => Some(Type::Int),
            "load_text" | "today" | "format_datetime" | "json_escape" | "json_get_string"
            | "http_get" | "http_post" | "http_get_headers" | "http_post_headers"
            | "substring" | "char_at" | "to_string" => {
                Some(Type::String)
            }
            "json_has" | "json_get_bool" => Some(Type::Bool),
            "json_get_float" | "parse_float" => Some(Type::Float),
            "split" | "args" => Some(Type::Array(Box::new(Type::String))),
            _ => None,
        },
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
    /// Every call site seen (span, callee, argument count, file, whether
    /// the callee name is a variable in scope there), for the unresolved
    /// check after the walk passes. The file and the variable flag let
    /// that check tell an undefined action (or a variable being called)
    /// apart from a genuinely ambiguous overload.
    calls: Vec<(Span, String, usize, String, bool)>,
    /// The first resolution error (reported after the walks).
    error: Option<Diagnostic>,
    /// Set once the fixpoint stalls: tied calls may then be broken by
    /// definition order when the call-site types can split them (see
    /// `InferCtx::tie_break_target`).
    tie_break: bool,
    /// (name, overload index) of overloads that lost a tie-break. They
    /// were never pinned by a body or a call, so `solve()` defaulting
    /// their numeric parameters to Int must not make them look like
    /// duplicates of the winner in the duplicate-signature check.
    tie_break_losers: HashSet<(String, usize)>,
}

fn variable_param(expr: &Expr) -> Option<&str> {
    if let Expr::Variable { name } = expr {
        Some(&name.name)
    } else {
        None
    }
}

/// The built-in action names, which no user action (or enum) may take.
fn is_builtin_action(name: &str) -> bool {
    matches!(
        name,
        "print"
            | "assert"
            | "len"
            | "append"
            | "remove_at"
            | "save_text"
            | "load_text"
            | "split"
            | "now"
            | "today"
            | "format_datetime"
            | "json_escape"
            | "json_has"
            | "json_get_string"
            | "json_get_int"
            | "json_get_float"
            | "json_get_bool"
            | "http_get"
            | "http_post"
            | "http_get_headers"
            | "http_post_headers"
            | "http_status"
            | "substring"
            | "char_at"
            | "to_string"
            | "parse_int"
            | "parse_float"
            | "args"
            | "exit"
            | "eprint"
    )
}

fn capitalize(word: &str) -> String {
    let mut chars = word.chars();
    match chars.next() {
        Some(first) => first.to_uppercase().collect::<String>() + chars.as_str(),
        None => String::new(),
    }
}

fn is_rrggbb(value: &str) -> bool {
    value.len() == 7
        && value.starts_with('#')
        && value[1..].chars().all(|c| c.is_ascii_hexdigit())
}

// ---------------------------------------------------------------------------
// Return-type inference for actions.
//
// An action's return type is the type of the expressions in its `return`
// statements: no returns (or only bare `return`) means Void, and every
// valued return in one action must agree. The inference runs to a fixpoint
// so that chains (`a` returns `b()`) and recursion (`fib` returns
// `fib(n - 1) + fib(n - 2)`) resolve: a return whose type is not known yet
// is simply retried on the next pass. The main analysis phase re-checks
// every return expression against the inferred signature, so this pass only
// ever picks the signature — it cannot let a mistyped program through.
// ---------------------------------------------------------------------------

fn infer_return_types(
    overload_decls: &[(&str, usize, &[Ident], &Stmt)],
    program: &Program,
    solver: &Inference,
    resolved: &HashMap<Span, usize>,
    structs: &HashMap<String, StructDef>,
    enums: &HashMap<String, EnumDef>,
) -> Result<HashMap<(String, usize), Type>, Diagnostic> {
    let mut ret: HashMap<(String, usize), Option<Type>> = overload_decls
        .iter()
        .map(|(name, oi, _, _)| ((name.to_string(), *oi), None))
        .collect();

    loop {
        let mut changed = false;
        // Top-level variables are visible inside actions, so rebuild their
        // types from the current knowledge each pass.
        let top_scope = infer_top_scope_for_returns(program, solver, &ret, resolved, structs, enums);
        for (name, oi, params, stmt) in overload_decls {
            if let Stmt::Action { body, .. } = stmt {
                let mut ctx = RetInferCtx {
                    action: name,
                    overload: *oi,
                    params,
                    solver,
                    ret: &mut ret,
                    resolved,
                    structs,
                    enums,
                    top_scope: &top_scope,
                    scope: HashMap::new(),
                    changed: false,
                };
                for statement in &body.statements {
                    ctx.walk_stmt(statement)?;
                }
                changed |= ctx.changed;
            }
        }
        if !changed {
            break;
        }
    }

    Ok(ret
        .into_iter()
        .map(|(name, ty)| (name, ty.unwrap_or(Type::Void)))
        .collect())
}

fn infer_top_scope_for_returns(
    program: &Program,
    solver: &Inference,
    ret: &HashMap<(String, usize), Option<Type>>,
    resolved: &HashMap<Span, usize>,
    structs: &HashMap<String, StructDef>,
    enums: &HashMap<String, EnumDef>,
) -> HashMap<String, Type> {
    let mut scope = HashMap::new();
    for stmt in &program.statements {
        let (name, value) = match stmt {
            Stmt::Let { name, value, .. }
            | Stmt::Var { name, value, .. }
            | Stmt::Const { name, value, .. } => (name, value),
            _ => continue,
        };
        if let Some(ty) = infer_expr_type(
            value,
            "__top",
            0,
            &[],
            solver,
            &HashMap::new(),
            &scope,
            ret,
            resolved,
            structs,
            enums,
        ) {
            scope.insert(name.name.clone(), ty);
        }
    }
    scope
}

/// The type of an expression, as far as the return-type inference can tell.
/// Returns None when the type depends on an action return type that is not
/// resolved yet (a later fixpoint pass retries it), or when the expression
/// is mistyped (the main analysis phase reports that error).
#[allow(clippy::too_many_arguments)]
fn infer_expr_type(
    expr: &Expr,
    action: &str,
    overload: usize,
    params: &[Ident],
    solver: &Inference,
    // Local scope: a name maps to None when a local shadows a
    // top-level variable but its type is not known yet.
    scope: &HashMap<String, Option<Type>>,
    top_scope: &HashMap<String, Type>,
    ret: &HashMap<(String, usize), Option<Type>>,
    resolved: &HashMap<Span, usize>,
    structs: &HashMap<String, StructDef>,
    enums: &HashMap<String, EnumDef>,
) -> Option<Type> {
    match expr {
        Expr::Literal { lit, .. } => Some(match lit {
            Literal::Int(_) => Type::Int,
            Literal::Float(_) => Type::Float,
            Literal::Str(_) => Type::String,
            Literal::Bool(_) => Type::Bool,
        }),
        Expr::Variable { name } => {
            if let Some(index) = params.iter().position(|p| p.name == name.name) {
                return Some(solver.param_type(action, overload, index));
            }
            match scope.get(&name.name) {
                Some(local) => local.clone(),
                None => top_scope.get(&name.name).cloned(),
            }
        }
        Expr::Unary { op, expr, .. } => match op {
            UnaryOp::Not => Some(Type::Bool),
            UnaryOp::Negate => infer_expr_type(
                expr, action, overload, params, solver, scope, top_scope, ret, resolved, structs, enums,
            ),
        },
        Expr::Binary {
            left, op, right, ..
        } => {
            let l = infer_expr_type(
                left, action, overload, params, solver, scope, top_scope, ret, resolved, structs, enums,
            )?;
            let r = infer_expr_type(
                right, action, overload, params, solver, scope, top_scope, ret, resolved, structs, enums,
            )?;
            match op {
                BinaryOp::Add | BinaryOp::Sub | BinaryOp::Mul | BinaryOp::Div | BinaryOp::Mod => {
                    merge_partial(&l, &r)
                }
                BinaryOp::Equal
                | BinaryOp::NotEqual
                | BinaryOp::Less
                | BinaryOp::LessEq
                | BinaryOp::Greater
                | BinaryOp::GreaterEq
                | BinaryOp::And
                | BinaryOp::Or => Some(Type::Bool),
            }
        }
        Expr::Call { callee, span, .. } => {
            if callee.name == "print" || callee.name == "eprint" || callee.name == "assert" || callee.name == "append" || callee.name == "remove_at" || callee.name == "save_text" || callee.name == "exit" {
                return Some(Type::Void);
            }
            if callee.name == "len" || callee.name == "now" || callee.name == "json_get_int" || callee.name == "http_status" || callee.name == "parse_int" {
                return Some(Type::Int);
            }
            if callee.name == "load_text"
                || callee.name == "today"
                || callee.name == "format_datetime"
                || callee.name == "json_escape"
                || callee.name == "json_get_string"
                || callee.name == "http_get"
                || callee.name == "http_post"
                || callee.name == "http_get_headers"
                || callee.name == "http_post_headers"
                || callee.name == "substring"
                || callee.name == "char_at"
                || callee.name == "to_string"
            {
                return Some(Type::String);
            }
            if callee.name == "json_has" || callee.name == "json_get_bool" {
                return Some(Type::Bool);
            }
            if callee.name == "json_get_float" || callee.name == "parse_float" {
                return Some(Type::Float);
            }
            if callee.name == "split" || callee.name == "args" {
                return Some(Type::Array(Box::new(Type::String)));
            }
            let target = resolved.get(span)?;
            ret.get(&(callee.name.clone(), *target))
                .and_then(|ty| ty.clone())
        }
        Expr::StructLit { name, .. } => {
            if structs.contains_key(&name.name) {
                Some(Type::Struct(name.name.clone()))
            } else {
                None
            }
        }
        Expr::EnumLit {
            enum_name,
            type_args,
            variant,
            args,
            ..
        } => {
            let arg_types: Vec<Option<Type>> = args
                .iter()
                .map(|a| {
                    infer_expr_type(
                        a, action, overload, params, solver, scope, top_scope, ret, resolved,
                        structs, enums,
                    )
                })
                .collect();
            simple_enum_type(
                &enum_name.name,
                &variant.name,
                type_args,
                &arg_types,
                structs,
                enums,
            )
        }
        Expr::Field { base, field, .. } => {
            if let Expr::Variable { name } = base.as_ref() {
                if enums.contains_key(&name.name)
                    && !params.iter().any(|p| p.name == name.name)
                    && !scope.contains_key(&name.name)
                    && !top_scope.contains_key(&name.name)
                {
                    return simple_enum_type(
                        &name.name,
                        &field.name,
                        &[],
                        &[],
                        structs,
                        enums,
                    );
                }
            }
            let base_ty = infer_expr_type(
                base, action, overload, params, solver, scope, top_scope, ret, resolved, structs, enums,
            )?;
            match &base_ty {
                Type::Struct(name) => structs.get(name).and_then(|def| {
                    def.fields
                        .iter()
                        .find(|(n, _)| n == &field.name)
                        .map(|(_, t)| t.clone())
                }),
                _ => None,
            }
        }
        Expr::Array { elements, .. } => {
            let mut elem_type: Option<Type> = None;
            for element in elements {
                let ty = infer_expr_type(
                    element, action, overload, params, solver, scope, top_scope, ret, resolved,
                    structs, enums,
                )?;
                elem_type = Some(match elem_type {
                    None => ty,
                    Some(first) => merge_partial(&first, &ty)?,
                });
            }
            elem_type.map(|t| Type::Array(Box::new(t)))
        }
        Expr::Index { base, .. } => {
            let base_ty = infer_expr_type(
                base, action, overload, params, solver, scope, top_scope, ret, resolved, structs, enums,
            )?;
            match base_ty {
                Type::Array(elem) => Some(*elem),
                _ => None,
            }
        }
    }
}

struct RetInferCtx<'a> {
    action: &'a str,
    overload: usize,
    params: &'a [Ident],
    solver: &'a Inference,
    ret: &'a mut HashMap<(String, usize), Option<Type>>,
    resolved: &'a HashMap<Span, usize>,
    structs: &'a HashMap<String, StructDef>,
    enums: &'a HashMap<String, EnumDef>,
    top_scope: &'a HashMap<String, Type>,
    scope: HashMap<String, Option<Type>>,
    changed: bool,
}

impl<'a> RetInferCtx<'a> {
    fn walk_stmt(&mut self, stmt: &Stmt) -> Result<(), Diagnostic> {
        match stmt {
            Stmt::Let { name, value, .. }
            | Stmt::Var { name, value, .. }
            | Stmt::Const { name, value, .. } => {
                // Record the local even when its type is unknown
                // (None): it shadows a top-level variable of the
                // same name for return-type inference.
                let ty = self.expr_type(value);
                self.scope.insert(name.name.clone(), ty);
            }
            Stmt::Assign { .. } => {
                // An assignment cannot change a variable's type (the
                // analyzer enforces that), so it cannot affect the return
                // type either.
            }
            Stmt::Return { value, span } => {
                let ty = match value {
                    None => Type::Void,
                    Some(expr) => match self.expr_type(expr) {
                        Some(ty) => ty,
                        // Type not known yet (it depends on a return type
                        // that is still unresolved): retry on the next pass.
                        None => return Ok(()),
                    },
                };
                self.constrain_return(ty, *span)?;
            }
            Stmt::If {
                then_branch,
                else_branch,
                ..
            } => {
                for s in &then_branch.statements {
                    self.walk_stmt(s)?;
                }
                if let Some(block) = else_branch {
                    for s in &block.statements {
                        self.walk_stmt(s)?;
                    }
                }
            }
            Stmt::While { body, .. } | Stmt::Repeat { body, .. } => {
                for s in &body.statements {
                    self.walk_stmt(s)?;
                }
            }
            Stmt::For {
                item,
                index,
                iterable,
                body,
                ..
            } => {
                if let Some(Type::Array(elem)) = self.expr_type(iterable) {
                    self.scope.insert(item.name.clone(), Some(*elem));
                }
                if let Some(index) = index {
                    self.scope.insert(index.name.clone(), Some(Type::Int));
                }
                for s in &body.statements {
                    self.walk_stmt(s)?;
                }
            }
            Stmt::Break { .. } | Stmt::Continue { .. } => {}
            Stmt::Match { target, arms, .. } => {
                let target_enum = match self.expr_type(target) {
                    Some(Type::Enum(name, args)) => Some((name, args)),
                    _ => None,
                };
                for arm in arms {
                    let mut inserted: Vec<(String, Option<Option<Type>>)> = Vec::new();
                    if let (Some((enum_name, type_args)), Pattern::Variant { name, bindings, .. }) =
                        (&target_enum, &arm.pattern)
                    {
                        if let Some(payload) = self
                            .enums
                            .get(enum_name)
                            .and_then(|def| def.payload_for(&name.name, type_args))
                        {
                            for (binding, ty) in bindings.iter().zip(payload.iter()) {
                                if binding.name != "_" {
                                    let old = self
                                        .scope
                                        .insert(binding.name.clone(), Some(ty.clone()));
                                    inserted.push((binding.name.clone(), old));
                                }
                            }
                        }
                    }
                    let mut result = Ok(());
                    for s in &arm.body.statements {
                        if let Err(diag) = self.walk_stmt(s) {
                            result = Err(diag);
                            break;
                        }
                    }
                    for (name, old) in inserted {
                        match old {
                            Some(ty) => {
                                self.scope.insert(name, ty);
                            }
                            None => {
                                self.scope.remove(&name);
                            }
                        }
                    }
                    result?;
                }
            }
            Stmt::Action { .. } => {}
            Stmt::UiApp { .. } => {}
            Stmt::Import { .. } | Stmt::StructDecl { .. } | Stmt::EnumDecl { .. } => {}
            Stmt::Expr(_) => {}
        }
        Ok(())
    }

    fn expr_type(&self, expr: &Expr) -> Option<Type> {
        infer_expr_type(
            expr,
            self.action,
            self.overload,
            self.params,
            self.solver,
            &self.scope,
            self.top_scope,
            self.ret,
            self.resolved,
            self.structs,
            self.enums,
        )
    }

    fn constrain_return(&mut self, ty: Type, span: Span) -> Result<(), Diagnostic> {
        let slot = self
            .ret
            .entry((self.action.to_string(), self.overload))
            .or_insert(None);
        match slot {
            None => {
                *slot = Some(ty);
                self.changed = true;
                Ok(())
            }
            // Partial returns merge across paths: Ok(text) on one,
            // Err(msg) on another settles Result<String, String>.
            Some(existing) => match merge_partial(existing, &ty) {
                Some(merged) => {
                    if merged != *existing {
                        *slot = Some(merged);
                        self.changed = true;
                    }
                    Ok(())
                }
                None => Err(Diagnostic::error(
                "Semantic Error",
                "<inference>",
                span,
                format!(
                    "Action '{}' returns incompatible types: {:?} and {:?}.",
                    self.action, existing, ty
                ),
                Some("Make every return in an action produce the same type.".into()),
                )),
            },
        }
    }
}

/// Does this block guarantee to return (its last statement is a `return`,
/// or an `if`/`else` whose branches both guarantee to return)? Used to
/// reject actions that declare a return type but can fall off the end.
fn block_definitely_returns(block: &Block) -> bool {
    block
        .statements
        .last()
        .map_or(false, stmt_definitely_returns)
}

fn stmt_definitely_returns(stmt: &Stmt) -> bool {
    match stmt {
        Stmt::Return { .. } => true,
        // A match guarantees a return when every arm does (the
        // analyzer separately requires the arms to be exhaustive).
        Stmt::Match { arms, .. } => {
            !arms.is_empty() && arms.iter().all(|arm| block_definitely_returns(&arm.body))
        }
        Stmt::If {
            then_branch,
            else_branch,
            ..
        } => else_branch
            .as_ref()
            .map_or(false, |e| {
                block_definitely_returns(then_branch) && block_definitely_returns(e)
            }),
        _ => false,
    }
}

/// The builtin actions, for "did you mean" suggestions on an undefined
/// action call. Keep in step with the reserved-name list above.
const BUILTIN_ACTIONS: &[&str] = &[
    "print",
    "assert",
    "len",
    "append",
    "remove_at",
    "save_text",
    "load_text",
    "split",
    "now",
    "today",
    "format_datetime",
    "json_escape",
    "json_has",
    "json_get_string",
    "json_get_int",
    "json_get_float",
    "json_get_bool",
    "http_get",
    "http_post",
    "http_get_headers",
    "http_post_headers",
    "http_status",
    "substring",
    "char_at",
    "to_string",
    "parse_int",
    "parse_float",
    "args",
    "exit",
    "eprint",
];

/// The known name closest to `name` by edit distance, when it is close
/// enough to plausibly be a typo (distance at most 2). Ties break by
/// name so the suggestion is deterministic.
fn did_you_mean<'a>(name: &str, known: impl Iterator<Item = &'a str>) -> Option<String> {
    let mut best: Option<(usize, &str)> = None;
    for candidate in known {
        if candidate == name {
            continue;
        }
        let distance = edit_distance(name, candidate);
        if distance > 2 {
            continue;
        }
        if best.is_none_or(|(d, c)| distance < d || (distance == d && candidate < c)) {
            best = Some((distance, candidate));
        }
    }
    best.map(|(_, candidate)| candidate.to_string())
}

/// Levenshtein distance over characters.
fn edit_distance(a: &str, b: &str) -> usize {
    let a: Vec<char> = a.chars().collect();
    let b: Vec<char> = b.chars().collect();
    let mut prev: Vec<usize> = (0..=b.len()).collect();
    for (i, ca) in a.iter().enumerate() {
        let mut cur = vec![i + 1];
        for (j, cb) in b.iter().enumerate() {
            let cost = if ca == cb { 0 } else { 1 };
            cur.push((prev[j] + cost).min(prev[j + 1] + 1).min(cur[j] + 1));
        }
        prev = cur;
    }
    prev[b.len()]
}
