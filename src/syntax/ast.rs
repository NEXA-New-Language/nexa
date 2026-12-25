use crate::span::Span;

#[derive(Debug, Clone, PartialEq)]
pub struct Program {
    pub statements: Vec<Stmt>,
    pub span: Span,
    /// The file each top-level statement came from, parallel to
    /// `statements`. A program parsed from a single source repeats that
    /// file; the module loader splices the imported files' entries in, so
    /// diagnostics can name the file an error actually lives in.
    pub sources: Vec<String>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Ident {
    pub name: String,
    pub span: Span,
}

#[derive(Debug, Clone, PartialEq)]
pub enum Literal {
    Int(i64),
    Float(f64),
    Str(String),
    Bool(bool),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BinaryOp {
    Add,
    Sub,
    Mul,
    Div,
    Mod,
    Equal,
    NotEqual,
    Less,
    LessEq,
    Greater,
    GreaterEq,
    And,
    Or,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UnaryOp {
    Negate,
    Not,
}

#[derive(Debug, Clone, PartialEq)]
pub enum Expr {
    Literal {
        lit: Literal,
        span: Span,
    },
    Variable {
        name: Ident,
    },
    Unary {
        op: UnaryOp,
        expr: Box<Expr>,
        span: Span,
    },
    Binary {
        left: Box<Expr>,
        op: BinaryOp,
        right: Box<Expr>,
        span: Span,
    },
    Call {
        callee: Ident,
        args: Vec<Expr>,
        span: Span,
    },
    /// A struct literal: `Point { x: 10, y: 20 }`.
    StructLit {
        name: Ident,
        fields: Vec<(Ident, Expr)>,
        span: Span,
    },
    /// Field access: `p.x`, `player.pos.x`.
    Field {
        base: Box<Expr>,
        field: Ident,
        span: Span,
    },
    /// An array literal: `[1, 2, 3]`. All elements must have the same type.
    Array {
        elements: Vec<Expr>,
        span: Span,
    },
    /// Indexing: `a[0]`, `grid[1][1]`.
    Index {
        base: Box<Expr>,
        index: Box<Expr>,
        span: Span,
    },
    /// An enum value: `Screen.List`, `Shape.Circle(2.0)`, or with
    /// explicit type arguments `Option<Int>.None`. `has_parens`
    /// distinguishes `Point` from `Point()`: the empty-parentheses
    /// form parses but is a semantic error (write it without
    /// parentheses), so the parser records which form was written.
    EnumLit {
        enum_name: Ident,
        type_args: Vec<TypeExpr>,
        variant: Ident,
        args: Vec<Expr>,
        has_parens: bool,
        span: Span,
    },
}

impl Expr {
    pub fn span(&self) -> Span {
        match self {
            Expr::Literal { span, .. } => *span,
            Expr::Variable { name } => name.span,
            Expr::Unary { span, .. } => *span,
            Expr::Binary { span, .. } => *span,
            Expr::Call { span, .. } => *span,
            Expr::StructLit { span, .. } => *span,
            Expr::Field { span, .. } => *span,
            Expr::Array { span, .. } => *span,
            Expr::Index { span, .. } => *span,
            Expr::EnumLit { span, .. } => *span,
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct Block {
    pub statements: Vec<Stmt>,
    pub span: Span,
}

#[derive(Debug, Clone, PartialEq)]
pub enum ImportTarget {
    /// `import "path/to/file.nexa"` — a path relative to the directory of
    /// the file containing the import. Must end in `.nexa`.
    File(String),
    /// `import name` — a package declared in ilico.toml `[dependencies]`,
    /// resolved to that package's entry file.
    Package(String),
}

/// A type as written in a declaration: a name (`Int`, `Point`,
/// `Screen`), an array type (`[Int]`), or a name with type arguments
/// (`Option<Int>`). Resolved by the analyzer. Type expressions appear
/// only in declarations (struct fields, enum variant payloads, and
/// explicit type arguments on an enum value).
#[derive(Debug, Clone, PartialEq)]
pub enum TypeExpr {
    Named {
        name: Ident,
        args: Vec<TypeExpr>,
    },
    Array {
        elem: Box<TypeExpr>,
        span: Span,
    },
}

impl TypeExpr {
    pub fn span(&self) -> Span {
        match self {
            TypeExpr::Named { name, .. } => name.span,
            TypeExpr::Array { span, .. } => *span,
        }
    }
}

/// One field of a struct declaration: `x: Int`.
#[derive(Debug, Clone, PartialEq)]
pub struct StructField {
    pub name: Ident,
    /// The field type as written; resolved by the analyzer.
    pub ty: TypeExpr,
}

/// One variant of an enum declaration: `List`, or with a payload
/// `Circle(Float)`. `payload` is None when no parentheses were
/// written; `Some(vec![])` is the `Point()` form, which parses but
/// is a semantic error.
#[derive(Debug, Clone, PartialEq)]
pub struct EnumVariant {
    pub name: Ident,
    pub payload: Option<Vec<TypeExpr>>,
}

/// One arm of a `match`: a pattern and its block body.
#[derive(Debug, Clone, PartialEq)]
pub struct MatchArm {
    pub pattern: Pattern,
    pub body: Block,
    pub span: Span,
}

/// A `match` pattern: a variant (`List`, `Shape.Circle(r)`,
/// qualified or bare) or the wildcard `_`. `has_parens` records the
/// `Point()` form, a semantic error like in construction. Bindings
/// are names, or `_` for a discarded payload.
#[derive(Debug, Clone, PartialEq)]
pub enum Pattern {
    Variant {
        qualifier: Option<Ident>,
        name: Ident,
        bindings: Vec<Ident>,
        has_parens: bool,
        span: Span,
    },
    Wildcard {
        span: Span,
    },
}

impl Pattern {
    pub fn span(&self) -> Span {
        match self {
            Pattern::Variant { span, .. } => *span,
            Pattern::Wildcard { span } => *span,
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub enum Stmt {
    /// An import directive. The module loader resolves it before semantic
    /// analysis and splices the imported file's statements in its place, so
    /// no `Import` should ever reach the analyzer at the top level.
    Import {
        target: ImportTarget,
        span: Span,
    },
    /// A struct declaration: `struct Point { x: Int, y: Int }`.
    StructDecl {
        name: Ident,
        fields: Vec<StructField>,
        span: Span,
    },
    /// An enum declaration: `enum Screen { List, Stats }`, or with
    /// type parameters `enum Option<T> { Some(T), None }` (generic
    /// enums are a later slice; the syntax is parsed now so the
    /// analyzer can reject it with a clear message).
    EnumDecl {
        name: Ident,
        type_params: Vec<Ident>,
        variants: Vec<EnumVariant>,
        span: Span,
    },
    /// A `match` statement: `match screen { List { ... } _ { ... } }`.
    /// `keyword_span` is the `match` keyword, where exhaustiveness
    /// errors point.
    Match {
        target: Expr,
        arms: Vec<MatchArm>,
        keyword_span: Span,
        span: Span,
    },
    Let {
        name: Ident,
        value: Expr,
        span: Span,
    },
    Var {
        name: Ident,
        value: Expr,
        span: Span,
    },
    Const {
        name: Ident,
        value: Expr,
        span: Span,
    },
    /// Assignment to a variable (`x = ...`) or an array element
    /// (`a[i] = ...`). The target is validated by the parser to be a
    /// `Variable` or an `Index` expression.
    Assign {
        /// A variable (`x = ...`), a struct field (`p.x = ...`), or an
        /// array element (`a[i] = ...`).
        target: Expr,
        value: Expr,
        span: Span,
    },
    Action {
        name: Ident,
        params: Vec<Ident>,
        body: Block,
        span: Span,
    },
    If {
        condition: Expr,
        then_branch: Block,
        else_branch: Option<Block>,
        span: Span,
    },
    While {
        condition: Expr,
        body: Block,
        span: Span,
    },
    Repeat {
        count: Expr,
        body: Block,
        span: Span,
    },
    /// A `for` loop over an array: `for item in items { ... }`, or
    /// with the index, `for item, i in items { ... }` (the same shape
    /// as the UI `ForEach(item, i in items)`). The iterable is
    /// evaluated once; `item` (and `index`) are bound fresh for each
    /// element and are immutable, like `let`.
    For {
        item: Ident,
        index: Option<Ident>,
        iterable: Expr,
        body: Block,
        span: Span,
    },
    /// `break`: leave the innermost enclosing loop (`while`,
    /// `repeat` or `for`). Outside a loop it is a semantic error.
    Break {
        span: Span,
    },
    /// `continue`: jump to the next iteration of the innermost
    /// enclosing loop. Outside a loop it is a semantic error.
    Continue {
        span: Span,
    },
    /// `return <expr>` (or bare `return`) inside an action: hands the value
    /// back to the caller. Top-level `return` and returning a value from a
    /// UI event handler are rejected by semantic analysis.
    Return {
        value: Option<Expr>,
        span: Span,
    },
    /// A whole NEXA UI 1.0 application (`app("Name") { ... }`, spec section 7).
    /// It is the only top-level item of a UI program.
    UiApp { app: UiApp, span: Span },
    Expr(Expr),
}

impl Stmt {
    pub fn span(&self) -> Span {
        match self {
            Stmt::Import { span, .. } => *span,
            Stmt::StructDecl { span, .. } => *span,
            Stmt::EnumDecl { span, .. } => *span,
            Stmt::Match { span, .. } => *span,
            Stmt::Let { span, .. } => *span,
            Stmt::Var { span, .. } => *span,
            Stmt::Const { span, .. } => *span,
            Stmt::Assign { span, .. } => *span,
            Stmt::Action { span, .. } => *span,
            Stmt::If { span, .. } => *span,
            Stmt::While { span, .. } => *span,
            Stmt::Repeat { span, .. } => *span,
            Stmt::For { span, .. } => *span,
            Stmt::Break { span } => *span,
            Stmt::Continue { span } => *span,
            Stmt::Return { span, .. } => *span,
            Stmt::UiApp { span, .. } => *span,
            Stmt::Expr(expr) => expr.span(),
        }
    }
}

// ---------------------------------------------------------------------------
// NEXA UI 1.0 AST (NEXA UI Language Specification 1.0, section 7 EBNF).
//
//   ui_app          = "app", "(", string, ")", "{", { ui_item }, "}" ;
//   ui_item         = state_decl | window_decl ;
//   state_decl      = "state", identifier, "=", expression ;
//   window_decl     = "Window", "{", { window_item }, "}" ;
//   window_item     = property | component ;
//   component       = layout_component | text_component | button_component
//                   | input_component | checkbox_component
//                   | spacer_component | divider_component | image_component
//                   | foreach_component ;
//   foreach_component = "ForEach", "(", identifier, ",", identifier, "in",
//                       expression, ")", "{", { component_item }, "}" ;
//   layout_component = layout_name, "{", { component_item }, "}" ;
//   component_item  = property | component | event_handler | change_handler ;
// ---------------------------------------------------------------------------

/// The root of a UI program: `app("Name") { state ... Window { ... } }`.
#[derive(Debug, Clone, PartialEq)]
pub struct UiApp {
    pub name: String,
    pub name_span: Span,
    pub states: Vec<UiState>,
    pub window: Option<UiWindow>,
    pub span: Span,
}

/// `state count = 0` inside an `app` block. The type is inferred from the
/// initializer (Int, Float, String, Bool, a struct or an array) and the
/// state is mutable.
#[derive(Debug, Clone, PartialEq)]
pub struct UiState {
    pub name: Ident,
    pub value: Expr,
    pub span: Span,
}

#[derive(Debug, Clone, PartialEq)]
pub struct UiWindow {
    pub items: Vec<UiItem>,
    pub span: Span,
}

/// One item inside a Window or layout block.
#[derive(Debug, Clone, PartialEq)]
pub enum UiItem {
    Property(UiProperty),
    Component(UiComponent),
    EventHandler(UiEventHandler),
    ChangeHandler(UiChangeHandler),
}

/// `title("Counter")`, `size(480, 320)`, `spacing(12)`, ...
#[derive(Debug, Clone, PartialEq)]
pub struct UiProperty {
    pub name: Ident,
    pub args: Vec<Expr>,
    pub span: Span,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LayoutKind {
    Column,
    Row,
    Container,
    /// `Scroll { ... }`: a vertically scrolling container.
    Scroll,
}

#[derive(Debug, Clone, PartialEq)]
pub enum UiComponent {
    Layout {
        kind: LayoutKind,
        items: Vec<UiItem>,
        span: Span,
    },
    Text {
        value: Expr,
        /// Style props: `Text("Title") { color("#1E90FF") font_size(24) }`.
        props: Vec<UiProperty>,
        span: Span,
    },
    Button {
        label: Expr,
        handler: Option<UiEventHandler>,
        props: Vec<UiProperty>,
        span: Span,
    },
    TextField {
        bound: Expr,
        handler: Option<UiChangeHandler>,
        span: Span,
    },
    Checkbox {
        /// Optional display label: `Checkbox("Agree", checked)`. The
        /// one-argument form `Checkbox(checked)` has no label and shows
        /// the bound variable's name, as before.
        label: Option<Expr>,
        bound: Expr,
        handler: Option<UiChangeHandler>,
        span: Span,
    },
    Spacer {
        span: Span,
    },
    Divider {
        span: Span,
    },
    Image {
        source: Expr,
        span: Span,
    },
    /// `ForEach(todo, i in todos) { ... }`: render the template once per
    /// element of an array. `todo` is bound to the element and `i` to its
    /// index; both are visible inside the template (including handlers).
    ForEach {
        items: Expr,
        item: Ident,
        index: Ident,
        template: Vec<UiItem>,
        span: Span,
    },
    /// `if cond { ... } else { ... }` inside the UI tree: render only
    /// the taken branch. `else if` is an else branch holding one If.
    If {
        cond: Expr,
        then_items: Vec<UiItem>,
        else_items: Vec<UiItem>,
        span: Span,
    },
    /// `Tabs(screen, ["List", "Stats"])`: a tab bar bound to a String
    /// state; clicking a tab sets the state to that label, and `if`
    /// branches on it render the screens.
    Tabs {
        bound: Expr,
        labels: Expr,
        span: Span,
    },
}

impl UiComponent {
    pub fn span(&self) -> Span {
        match self {
            UiComponent::Layout { span, .. }
            | UiComponent::Text { span, .. }
            | UiComponent::Button { span, .. }
            | UiComponent::TextField { span, .. }
            | UiComponent::Checkbox { span, .. }
            | UiComponent::Spacer { span, .. }
            | UiComponent::Divider { span, .. }
            | UiComponent::Image { span, .. }
            | UiComponent::ForEach { span, .. }
            | UiComponent::If { span, .. }
            | UiComponent::Tabs { span, .. } => *span,
        }
    }
}

/// `on_click { ... }` on a Button.
#[derive(Debug, Clone, PartialEq)]
pub struct UiEventHandler {
    pub body: Block,
    pub span: Span,
}

/// `on_change(value) { ... }` on a TextField (String) or Checkbox (Bool).
#[derive(Debug, Clone, PartialEq)]
pub struct UiChangeHandler {
    pub param: Ident,
    pub body: Block,
    pub span: Span,
}
