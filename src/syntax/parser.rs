use crate::diagnostics::Diagnostic;
use crate::span::Span;
use crate::syntax::ast::*;
use crate::syntax::token::{Token, TokenKind};

/// How deeply expressions and blocks may nest syntactically
/// (parentheses, unary operators, call arguments, nested blocks and
/// UI components). The parser is recursive, so without a bound a
/// generated or pasted program like `((((...))))` overflows the
/// compiler's own stack and aborts instead of reporting an error.
/// 512 levels is far beyond hand-written code.
const MAX_NESTING_DEPTH: usize = 512;

/// How deep the finished syntax tree may be. Left-associative chains
/// (`1 + 1 + 1 + ...`, `a[0][0][0]...`) are parsed iteratively, so
/// they do not hit the nesting bound above, but the analyzer and the
/// backends walk the tree recursively. Compilation runs on a large
/// stack (see `with_compiler_stack` in lib.rs), which handles this
/// depth comfortably; beyond it the program is rejected with a
/// diagnostic instead of aborting the compiler.
const MAX_TREE_DEPTH: usize = 10_000;

pub struct Parser<'a> {
    file_name: &'a str,
    tokens: Vec<Token>,
    cursor: usize,
    /// Current syntactic nesting depth (see MAX_NESTING_DEPTH).
    depth: usize,
    /// While parsing a `match` target, an empty `{}` after an
    /// identifier is the match's arm block, not an empty struct
    /// literal: `match s {}` must reach the exhaustiveness check
    /// instead of being read as matching against `s {}`.
    suppress_empty_struct_lit: bool,
}

impl<'a> Parser<'a> {
    pub fn new(file_name: &'a str, tokens: Vec<Token>) -> Self {
        Self {
            file_name,
            tokens,
            cursor: 0,
            depth: 0,
            suppress_empty_struct_lit: false,
        }
    }

    pub fn parse_program(&mut self) -> Result<Program, Diagnostic> {
        let mut statements = Vec::new();
        let start_span = self.current_span();

        self.skip_newlines();

        while !self.is_at_end() {
            let stmt = self.parse_statement()?;
            let is_block_stmt = matches!(
                stmt,
                Stmt::If { .. }
                    | Stmt::While { .. }
                    | Stmt::Repeat { .. }
                    | Stmt::For { .. }
                    | Stmt::Action { .. }
                    | Stmt::StructDecl { .. }
                    | Stmt::EnumDecl { .. }
                    | Stmt::Match { .. }
                    | Stmt::UiApp { .. }
            );
            statements.push(stmt);

            if self.is_at_end() {
                break;
            }

            // ブロック文 (if, while, repeat, action) 以外は改行が必須
            if !is_block_stmt && !self.check(&TokenKind::Newline) && !self.check(&TokenKind::RBrace)
            {
                let span = self.current_span();
                return Err(Diagnostic::error(
                    "Syntax Error",
                    self.file_name,
                    span,
                    "Expected newline to terminate statement.",
                    Some("Separate statements with a newline.".into()),
                ));
            }

            self.skip_newlines();
        }

        // An empty program (or only comments/newlines) has no previous
        // token; its span is just the start. It is a valid program
        // that does nothing.
        let end_span = if statements.is_empty() {
            start_span
        } else {
            self.previous_span()
        };
        let full_span = start_span.to(end_span);

        self.check_tree_depth(&statements)?;

        Ok(Program {
            sources: vec![self.file_name.to_string(); statements.len()],
            statements,
            span: full_span,
        })
    }

    fn parse_statement(&mut self) -> Result<Stmt, Diagnostic> {
        match self.peek_kind() {
            TokenKind::App => self.parse_ui_app(),
            TokenKind::Let => self.parse_var_decl(DeclKind::Let),
            TokenKind::Var => self.parse_var_decl(DeclKind::Var),
            TokenKind::Const => self.parse_var_decl(DeclKind::Const),
            TokenKind::Action => self.parse_action_decl(),
            TokenKind::Struct => self.parse_struct_decl(),
            TokenKind::Enum => self.parse_enum_decl(),
            TokenKind::Match => self.parse_match_stmt(),
            TokenKind::Import => self.parse_import_stmt(),
            TokenKind::If => self.parse_if_stmt(),
            TokenKind::While => self.parse_while_stmt(),
            TokenKind::Repeat => self.parse_repeat_stmt(),
            TokenKind::For => self.parse_for_stmt(),
            TokenKind::Break => Ok(Stmt::Break {
                span: self.advance().span,
            }),
            TokenKind::Continue => Ok(Stmt::Continue {
                span: self.advance().span,
            }),
            TokenKind::Return => self.parse_return_stmt(),
            _ => {
                // An expression statement, or an assignment whose target is
                // a variable (`x = ...`), a field (`p.x = ...`), or an
                // array element (`a[i] = ...`).
                let expr = self.parse_expression(0)?;
                if self.check(&TokenKind::Assign) {
                    match &expr {
                        Expr::Variable { .. }
                        | Expr::Field { .. }
                        | Expr::Index { .. }
                        // `Shape.Point = ...` parses so the analyzer
                        // can reject it with a dedicated message.
                        | Expr::EnumLit { .. } => {}
                        _ => {
                            return Err(Diagnostic::error(
                                "Syntax Error",
                                self.file_name,
                                expr.span(),
                                "Invalid assignment target.",
                                Some("Assign to a variable (x = ...), a struct field (p.x = ...) or an array element (a[i] = ...).".into()),
                            ));
                        }
                    }
                    self.advance();
                    let value = self.parse_expression(0)?;
                    let span = expr.span().to(value.span());
                    Ok(Stmt::Assign {
                        target: expr,
                        value,
                        span,
                    })
                } else {
                    Ok(Stmt::Expr(expr))
                }
            }
        }
    }

    /// `import "utils.nexa"` loads a file relative to this file; `import
    /// mylib` loads a package declared in ilico.toml `[dependencies]`.
    fn parse_import_stmt(&mut self) -> Result<Stmt, Diagnostic> {
        let start_span = self.advance().span;
        let tok = self.advance();
        let target = match tok.kind {
            TokenKind::Str(path) => ImportTarget::File(path),
            TokenKind::Ident(name) => ImportTarget::Package(name),
            _ => {
                return Err(Diagnostic::error(
                    "Syntax Error",
                    self.file_name,
                    tok.span,
                    "Expected a file path or a package name after 'import'.",
                    Some("Write import \"utils.nexa\" or import mylib.".into()),
                ));
            }
        };
        let span = start_span.to(tok.span);
        Ok(Stmt::Import { target, span })
    }

    fn parse_var_decl(&mut self, kind: DeclKind) -> Result<Stmt, Diagnostic> {
        let start_span = self.advance().span;
        let name = self.expect_identifier("variable name")?;

        self.expect(&TokenKind::Assign, "Expected '=' after variable name.")?;
        let value = self.parse_expression(0)?;
        let span = start_span.to(value.span());

        let stmt = match kind {
            DeclKind::Let => Stmt::Let { name, value, span },
            DeclKind::Var => Stmt::Var { name, value, span },
            DeclKind::Const => Stmt::Const { name, value, span },
        };
        Ok(stmt)
    }

    /// `struct Point { x: Int, y: Int }` — fields are `name: Type` lines,
    /// separated by newlines (a comma after a field is also accepted).
    fn parse_struct_decl(&mut self) -> Result<Stmt, Diagnostic> {
        let start_span = self.advance().span;
        let name = self.expect_identifier("struct name")?;
        self.skip_newlines();
        self.expect(&TokenKind::LBrace, "Expected '{' after struct name.")?;
        let mut fields = Vec::new();
        loop {
            self.skip_newlines();
            if self.check(&TokenKind::RBrace) {
                break;
            }
            let field_name = self.expect_identifier("field name")?;
            self.expect(&TokenKind::Colon, "Expected ':' after field name.")?;
            let ty = self.parse_type_expr()?;
            fields.push(StructField {
                name: field_name,
                ty,
            });
            // A comma after a field is accepted; a newline also separates.
            self.match_token(&TokenKind::Comma);
        }
        let rbrace = self.expect(&TokenKind::RBrace, "Expected '}' to end the struct.")?;
        let span = start_span.to(rbrace.span);
        Ok(Stmt::StructDecl {
            name,
            fields,
            span,
        })
    }
    /// A type in a declaration: a name (`Int`, `Screen`), an array
    /// type (`[Int]`), or a name with type arguments (`Option<Int>`).
    /// Type arguments are comma-separated; no trailing comma and no
    /// newlines inside, like call arguments.
    fn parse_type_expr(&mut self) -> Result<TypeExpr, Diagnostic> {
        self.enter()?;
        let result = self.parse_type_expr_inner();
        self.leave();
        result
    }

    fn parse_type_expr_inner(&mut self) -> Result<TypeExpr, Diagnostic> {
        if self.check(&TokenKind::LBracket) {
            let lbracket = self.advance();
            let elem = self.parse_type_expr()?;
            let rbracket = self.expect(&TokenKind::RBracket, "Expected ']' after array element type.")?;
            return Ok(TypeExpr::Array {
                elem: Box::new(elem),
                span: lbracket.span.to(rbracket.span),
            });
        }
        let name = self.expect_identifier("type name")?;
        let mut args = Vec::new();
        if self.match_token(&TokenKind::Less) {
            loop {
                args.push(self.parse_type_expr()?);
                if self.match_token(&TokenKind::Comma) {
                    continue;
                }
                break;
            }
            self.expect(&TokenKind::Greater, "Expected '>' after type arguments.")?;
        }
        Ok(TypeExpr::Named { name, args })
    }

    /// `enum Screen { List, Stats }` — variants are separated by
    /// newlines or commas (a trailing comma is allowed), like struct
    /// fields, except that two variants on one line need the comma:
    /// `Circle Float` (a forgotten parenthesis) must not read as two
    /// variants. A variant may carry a payload type list
    /// (`Circle(Float)`); whether payloads are supported is the
    /// analyzer's call. Type parameters (`enum Option<T>`) likewise
    /// parse now and are judged by the analyzer.
    fn parse_enum_decl(&mut self) -> Result<Stmt, Diagnostic> {
        let start_span = self.advance().span;
        let name = self.expect_identifier("enum name")?;
        let mut type_params = Vec::new();
        if self.match_token(&TokenKind::Less) {
            loop {
                type_params.push(self.expect_identifier("type parameter name")?);
                if self.match_token(&TokenKind::Comma) {
                    continue;
                }
                break;
            }
            self.expect(&TokenKind::Greater, "Expected '>' after type parameters.")?;
        }
        self.skip_newlines();
        self.expect(&TokenKind::LBrace, "Expected '{' after enum name.")?;
        let mut variants = Vec::new();
        loop {
            self.skip_newlines();
            if self.check(&TokenKind::RBrace) {
                break;
            }
            let variant_name = self.expect_identifier("variant name")?;
            let payload = if self.match_token(&TokenKind::LParen) {
                let mut types = Vec::new();
                if !self.check(&TokenKind::RParen) {
                    loop {
                        types.push(self.parse_type_expr()?);
                        if self.match_token(&TokenKind::Comma) {
                            continue;
                        }
                        break;
                    }
                }
                self.expect(&TokenKind::RParen, "Expected ')' after variant payload types.")?;
                Some(types)
            } else {
                None
            };
            variants.push(EnumVariant {
                name: variant_name,
                payload,
            });
            // Variants are separated by a comma or a newline; two
            // variants on one line without a comma is an error, so a
            // forgotten payload parenthesis cannot slip through.
            if self.match_token(&TokenKind::Comma) {
                continue;
            }
            if self.check(&TokenKind::Newline) || self.check(&TokenKind::RBrace) {
                continue;
            }
            return Err(Diagnostic::error(
                "Syntax Error",
                self.file_name,
                self.current_span(),
                "Expected a comma or newline between enum variants.",
                Some("Separate variants with a newline or a comma, e.g. `List, Stats`.".into()),
            ));
        }
        let rbrace = self.expect(&TokenKind::RBrace, "Expected '}' to end the enum.")?;
        let span = start_span.to(rbrace.span);
        Ok(Stmt::EnumDecl {
            name,
            type_params,
            variants,
            span,
        })
    }

    /// `match screen { List { ... } Stats { ... } _ { ... } }` — the
    /// target is an ordinary expression (evaluated once), each arm is
    /// a pattern and a block, and arms need no separator because the
    /// block's `}` ends them. A comma after an arm is an error with
    /// its own message.
    fn parse_match_stmt(&mut self) -> Result<Stmt, Diagnostic> {
        let keyword = self.advance();
        let keyword_span = keyword.span;
        // An empty `{}` right after the target identifier opens the
        // arm block; it is not an empty struct literal.
        let saved = self.suppress_empty_struct_lit;
        self.suppress_empty_struct_lit = true;
        let target = self.parse_expression(0);
        self.suppress_empty_struct_lit = saved;
        let target = target?;
        self.skip_newlines();
        self.expect(&TokenKind::LBrace, "Expected '{' after match target.")?;
        let mut arms = Vec::new();
        loop {
            self.skip_newlines();
            if self.check(&TokenKind::RBrace) {
                break;
            }
            let pattern = self.parse_pattern()?;
            let pattern_span = pattern.span();
            let body = self.parse_block()?;
            let span = pattern_span.to(body.span);
            arms.push(MatchArm {
                pattern,
                body,
                span,
            });
            if self.check(&TokenKind::Comma) {
                return Err(Diagnostic::error(
                    "Syntax Error",
                    self.file_name,
                    self.current_span(),
                    "Match arms are not separated by commas.",
                    Some("Remove the comma; the arm's block already ends the arm.".into()),
                ));
            }
        }
        let rbrace = self.expect(&TokenKind::RBrace, "Expected '}' to end the match.")?;
        let span = keyword_span.to(rbrace.span);
        Ok(Stmt::Match {
            target,
            arms,
            keyword_span,
            span,
        })
    }

    /// A match pattern: `_`, a bare variant (`List`, `Circle(r)`), or
    /// a qualified variant (`Shape.Circle(r)`). Bindings are names or
    /// `_`, comma-separated with no trailing comma.
    fn parse_pattern(&mut self) -> Result<Pattern, Diagnostic> {
        let first = self.expect_identifier("match pattern")?;
        if first.name == "_" {
            if self.check(&TokenKind::LParen) {
                return Err(Diagnostic::error(
                    "Syntax Error",
                    self.file_name,
                    self.current_span(),
                    "The wildcard pattern '_' takes no bindings.",
                    Some("Write the variant name to bind its payload, or '_' alone to match anything.".into()),
                ));
            }
            return Ok(Pattern::Wildcard { span: first.span });
        }
        let (qualifier, name) = if self.match_token(&TokenKind::Dot) {
            let variant = self.expect_identifier("variant name")?;
            (Some(first), variant)
        } else {
            (None, first)
        };
        let mut bindings = Vec::new();
        let mut has_parens = false;
        let mut span = match &qualifier {
            Some(q) => q.span.to(name.span),
            None => name.span,
        };
        if self.match_token(&TokenKind::LParen) {
            has_parens = true;
            if !self.check(&TokenKind::RParen) {
                loop {
                    bindings.push(self.expect_identifier("binding name")?);
                    if self.match_token(&TokenKind::Comma) {
                        continue;
                    }
                    break;
                }
            }
            let rparen = self.expect(&TokenKind::RParen, "Expected ')' after pattern bindings.")?;
            span = span.to(rparen.span);
        }
        Ok(Pattern::Variant {
            qualifier,
            name,
            bindings,
            has_parens,
            span,
        })
    }

    fn parse_action_decl(&mut self) -> Result<Stmt, Diagnostic> {
        let start_span = self.advance().span;
        let name = self.expect_identifier("function name")?;

        self.expect(&TokenKind::LParen, "Expected '(' after function name.")?;
        let mut params = Vec::new();

        if !self.check(&TokenKind::RParen) {
            loop {
                let param = self.expect_identifier("parameter name")?;
                params.push(param);

                if self.match_token(&TokenKind::Comma) {
                    continue;
                }
                break;
            }
        }

        self.expect(&TokenKind::RParen, "Expected ')' after parameter list.")?;
        let body = self.parse_block()?;
        let span = start_span.to(body.span);

        Ok(Stmt::Action {
            name,
            params,
            body,
            span,
        })
    }

    fn parse_if_stmt(&mut self) -> Result<Stmt, Diagnostic> {
        let start_span = self.advance().span;
        let condition = self.parse_expression(0)?;
        let then_branch = self.parse_block()?;

        self.skip_newlines();
        let else_branch = if self.match_token(&TokenKind::Else) {
            if self.check(&TokenKind::If) {
                let nested_if = self.parse_if_stmt()?;
                let span = nested_if.span();
                Some(Block {
                    statements: vec![nested_if],
                    span,
                })
            } else {
                Some(self.parse_block()?)
            }
        } else {
            None
        };

        let span = match &else_branch {
            Some(eb) => start_span.to(eb.span),
            None => start_span.to(then_branch.span),
        };

        Ok(Stmt::If {
            condition,
            then_branch,
            else_branch,
            span,
        })
    }

    fn parse_while_stmt(&mut self) -> Result<Stmt, Diagnostic> {
        let start_span = self.advance().span;
        let condition = self.parse_expression(0)?;
        let body = self.parse_block()?;
        let span = start_span.to(body.span);

        Ok(Stmt::While {
            condition,
            body,
            span,
        })
    }

    fn parse_repeat_stmt(&mut self) -> Result<Stmt, Diagnostic> {
        let start_span = self.advance().span;
        let count = self.parse_expression(0)?;
        let body = self.parse_block()?;
        let span = start_span.to(body.span);

        Ok(Stmt::Repeat { count, body, span })
    }

    /// `for item in items { ... }`, or with the index
    /// `for item, i in items { ... }` — the same shape as the UI
    /// `ForEach(item, i in items)`. `in` is a plain identifier here,
    /// not a keyword, exactly as in `ForEach`.
    fn parse_for_stmt(&mut self) -> Result<Stmt, Diagnostic> {
        let start_span = self.advance().span;
        let item = self.expect_identifier("loop item name")?;
        let index = if self.match_token(&TokenKind::Comma) {
            Some(self.expect_identifier("loop index name")?)
        } else {
            None
        };
        let in_tok = self.expect_identifier("'in' after the loop item name")?;
        if in_tok.name != "in" {
            return Err(Diagnostic::error(
                "Syntax Error",
                self.file_name,
                in_tok.span,
                format!(
                    "Expected 'in' after the loop item name, found '{}'.",
                    in_tok.name
                ),
                Some("Write for item in items { ... }, or for item, i in items { ... }.".into()),
            ));
        }
        let iterable = self.parse_expression(0)?;
        let body = self.parse_block()?;
        let span = start_span.to(body.span);

        Ok(Stmt::For {
            item,
            index,
            iterable,
            body,
            span,
        })
    }

    /// `return <expr>` or bare `return` (early exit from a void action).
    /// The value is optional: a newline, `}` or end of file right after
    /// `return` means the bare form.
    fn parse_return_stmt(&mut self) -> Result<Stmt, Diagnostic> {
        let start_span = self.advance().span;
        if self.check(&TokenKind::Newline)
            || self.check(&TokenKind::RBrace)
            || self.is_at_end()
        {
            return Ok(Stmt::Return {
                value: None,
                span: start_span,
            });
        }
        let value = self.parse_expression(0)?;
        let span = start_span.to(value.span());
        Ok(Stmt::Return {
            value: Some(value),
            span,
        })
    }

    fn parse_block(&mut self) -> Result<Block, Diagnostic> {
        self.enter()?;
        let result = self.parse_block_inner();
        self.leave();
        result
    }

    fn parse_block_inner(&mut self) -> Result<Block, Diagnostic> {
        self.skip_newlines();
        let lbrace = self.expect(&TokenKind::LBrace, "Expected '{' to start block.")?;
        self.skip_newlines();

        let mut statements = Vec::new();

        while !self.check(&TokenKind::RBrace) && !self.is_at_end() {
            let stmt = self.parse_statement()?;
            let is_block_stmt = matches!(
                stmt,
                Stmt::If { .. }
                    | Stmt::While { .. }
                    | Stmt::Repeat { .. }
                    | Stmt::For { .. }
                    | Stmt::Action { .. }
                    | Stmt::StructDecl { .. }
                    | Stmt::EnumDecl { .. }
                    | Stmt::Match { .. }
                    | Stmt::UiApp { .. }
            );
            statements.push(stmt);

            if self.check(&TokenKind::RBrace) {
                break;
            }

            if !is_block_stmt && !self.check(&TokenKind::Newline) {
                let span = self.current_span();
                return Err(Diagnostic::error(
                    "Syntax Error",
                    self.file_name,
                    span,
                    "Expected newline after statement in block.",
                    Some("Add a newline between statements.".into()),
                ));
            }

            self.skip_newlines();
        }

        let rbrace = self.expect(&TokenKind::RBrace, "Expected '}' to end block.")?;
        let span = lbrace.span.to(rbrace.span);

        Ok(Block { statements, span })
    }

    // ------------------------------------------------------------------
    // NEXA UI 1.0 parsing (spec section 7 EBNF).
    // ------------------------------------------------------------------

    fn parse_ui_app(&mut self) -> Result<Stmt, Diagnostic> {
        let start_span = self.advance().span; // `app`
        self.expect(&TokenKind::LParen, "Expected '(' after 'app'.")?;
        let (name, name_span) = self.expect_string("application name")?;
        self.expect(&TokenKind::RParen, "Expected ')' after application name.")?;
        self.skip_newlines();
        let lbrace = self.expect(&TokenKind::LBrace, "Expected '{' after app(...).")?;
        let _ = lbrace;
        self.skip_newlines();

        let mut states = Vec::new();
        let mut window: Option<UiWindow> = None;

        while !self.check(&TokenKind::RBrace) && !self.is_at_end() {
            match self.peek_kind() {
                TokenKind::State => {
                    states.push(self.parse_ui_state()?);
                }
                TokenKind::Ident(name) if name == "Window" => {
                    if window.is_some() {
                        return Err(Diagnostic::error(
                            "Syntax Error",
                            self.file_name,
                            self.current_span(),
                            "UI 1.0 allows only one Window per application.",
                            Some("Remove the extra Window block.".into()),
                        ));
                    }
                    window = Some(self.parse_ui_window()?);
                }
                _ => {
                    return Err(Diagnostic::error(
                        "Syntax Error",
                        self.file_name,
                        self.current_span(),
                        "Expected 'state' or 'Window' inside app(...).",
                        Some("A UI application contains state declarations and one Window."
                            .into()),
                    ));
                }
            }
            self.skip_newlines();
        }

        let rbrace = self.expect(&TokenKind::RBrace, "Expected '}' to end app(...).")?;
        let span = start_span.to(rbrace.span);
        Ok(Stmt::UiApp {
            app: UiApp {
                name,
                name_span,
                states,
                window,
                span,
            },
            span,
        })
    }

    fn parse_ui_state(&mut self) -> Result<UiState, Diagnostic> {
        let start_span = self.advance().span; // `state`
        let name = self.expect_identifier("state name")?;
        self.expect(&TokenKind::Assign, "Expected '=' after state name.")?;
        let value = self.parse_expression(0)?;
        let span = start_span.to(value.span());
        Ok(UiState { name, value, span })
    }

    fn parse_ui_window(&mut self) -> Result<UiWindow, Diagnostic> {
        let start_span = self.advance().span; // `Window`
        self.skip_newlines();
        self.expect(&TokenKind::LBrace, "Expected '{' after 'Window'.")?;
        let items = self.parse_ui_items()?;
        let rbrace = self.expect(&TokenKind::RBrace, "Expected '}' to end Window.")?;
        Ok(UiWindow {
            items,
            span: start_span.to(rbrace.span),
        })
    }

    /// Items of a Window or layout block: properties, components and (in
    /// layouts) event handlers. Newlines separate items.
    fn parse_ui_items(&mut self) -> Result<Vec<UiItem>, Diagnostic> {
        let mut items = Vec::new();
        loop {
            self.skip_newlines();
            if self.check(&TokenKind::RBrace) || self.is_at_end() {
                break;
            }
            items.push(self.parse_ui_item()?);
        }
        Ok(items)
    }

    fn parse_ui_item(&mut self) -> Result<UiItem, Diagnostic> {
        if matches!(self.peek_kind(), TokenKind::If) {
            return Ok(UiItem::Component(self.parse_ui_if()?));
        }
        match self.peek_kind() {
            TokenKind::Ident(name) => {
                let name = name.clone();
                if is_ui_property_name(&name) {
                    Ok(UiItem::Property(self.parse_ui_property()?))
                } else if is_ui_component_name(&name) {
                    Ok(UiItem::Component(self.parse_ui_component()?))
                } else if name == "on_click" {
                    self.advance();
                    let body = self.parse_block()?;
                    let span = body.span;
                    Ok(UiItem::EventHandler(UiEventHandler { body, span }))
                } else if name == "on_change" {
                    self.advance();
                    self.expect(&TokenKind::LParen, "Expected '(' after 'on_change'.")?;
                    let param = self.expect_identifier("event parameter name")?;
                    self.expect(&TokenKind::RParen, "Expected ')' after on_change parameter.")?;
                    let body = self.parse_block()?;
                    let span = param.span.to(body.span);
                    Ok(UiItem::ChangeHandler(UiChangeHandler {
                        param,
                        body,
                        span,
                    }))
                } else {
                    Err(Diagnostic::error(
                        "Syntax Error",
                        self.file_name,
                        self.current_span(),
                        format!("Unknown component or property '{}'.", name),
                        Some(
                            "Valid components: Window, Column, Row, Container, Text, Button, TextField, Checkbox, Spacer, Divider, Image, ForEach, Tabs, Scroll, if."
                                .into(),
                        ),
                    ))
                }
            }
            _ => Err(Diagnostic::error(
                "Syntax Error",
                self.file_name,
                self.current_span(),
                "Expected a property, component, or event handler here.",
                None,
            )),
        }
    }

    /// `if cond { items } else { items }` / `else if cond { items }`
    /// inside the UI tree (conditional rendering).
    fn parse_ui_if(&mut self) -> Result<UiComponent, Diagnostic> {
        self.enter()?;
        let result = self.parse_ui_if_inner();
        self.leave();
        result
    }

    fn parse_ui_if_inner(&mut self) -> Result<UiComponent, Diagnostic> {
        let if_tok = self.advance(); // `if`
        let cond = self.parse_expression(0)?;
        self.skip_newlines();
        self.expect(&TokenKind::LBrace, "Expected '{' after if condition.")?;
        let then_items = self.parse_ui_items()?;
        let mut end_span = self
            .expect(&TokenKind::RBrace, "Expected '}' to end if branch.")?
            .span;
        self.skip_newlines();
        let mut else_items = Vec::new();
        if matches!(self.peek_kind(), TokenKind::Else) {
            self.advance();
            self.skip_newlines();
            if matches!(self.peek_kind(), TokenKind::If) {
                let nested = self.parse_ui_if()?;
                end_span = nested.span();
                else_items.push(UiItem::Component(nested));
            } else {
                self.expect(&TokenKind::LBrace, "Expected '{' after else.")?;
                else_items = self.parse_ui_items()?;
                end_span = self
                    .expect(&TokenKind::RBrace, "Expected '}' to end else branch.")?
                    .span;
            }
        }
        Ok(UiComponent::If {
            cond,
            then_items,
            else_items,
            span: if_tok.span.to(end_span),
        })
    }

    fn parse_ui_property(&mut self) -> Result<UiProperty, Diagnostic> {
        let name = self.expect_identifier("property name")?;
        let start_span = name.span;
        self.expect(&TokenKind::LParen, "Expected '(' after property name.")?;
        let mut args = Vec::new();
        if !self.check(&TokenKind::RParen) {
            loop {
                args.push(self.parse_expression(0)?);
                if self.match_token(&TokenKind::Comma) {
                    continue;
                }
                break;
            }
        }
        let rparen = self.expect(&TokenKind::RParen, "Expected ')' after property arguments.")?;
        Ok(UiProperty {
            name,
            args,
            span: start_span.to(rparen.span),
        })
    }

    fn parse_ui_component(&mut self) -> Result<UiComponent, Diagnostic> {
        self.enter()?;
        let result = self.parse_ui_component_inner();
        self.leave();
        result
    }

    fn parse_ui_component_inner(&mut self) -> Result<UiComponent, Diagnostic> {
        let name_tok = self.advance();
        let name = match &name_tok.kind {
            TokenKind::Ident(n) => n.clone(),
            _ => unreachable!("parse_ui_component called on a non-identifier"),
        };
        let start_span = name_tok.span;
        match name.as_str() {
            "Column" | "Row" | "Container" | "Scroll" => {
                let kind = match name.as_str() {
                    "Column" => LayoutKind::Column,
                    "Row" => LayoutKind::Row,
                    "Scroll" => LayoutKind::Scroll,
                    _ => LayoutKind::Container,
                };
                self.skip_newlines();
                self.expect(&TokenKind::LBrace, "Expected '{' after layout name.")?;
                let items = self.parse_ui_items()?;
                let rbrace = self.expect(&TokenKind::RBrace, "Expected '}' to end layout.")?;
                Ok(UiComponent::Layout {
                    kind,
                    items,
                    span: start_span.to(rbrace.span),
                })
            }
            "Text" => {
                self.expect(&TokenKind::LParen, "Expected '(' after 'Text'.")?;
                let value = self.parse_expression(0)?;
                let rparen =
                    self.expect(&TokenKind::RParen, "Expected ')' after Text argument.")?;
                let mut end_span = rparen.span;
                let mut props = Vec::new();
                self.skip_newlines();
                if self.check(&TokenKind::LBrace) {
                    self.advance();
                    loop {
                        self.skip_newlines();
                        if self.check(&TokenKind::RBrace) || self.is_at_end() {
                            break;
                        }
                        match self.peek_kind() {
                            TokenKind::Ident(name) if is_ui_property_name(name) => {
                                props.push(self.parse_ui_property()?);
                            }
                            _ => {
                                return Err(Diagnostic::error(
                                    "Syntax Error",
                                    self.file_name,
                                    self.current_span(),
                                    "A Text block may only contain properties.",
                                    Some("Example: Text(\"Title\") { font_size(24) bold(true) }".into()),
                                ));
                            }
                        }
                    }
                    end_span = self
                        .expect(&TokenKind::RBrace, "Expected '}' to end Text block.")?
                        .span;
                }
                Ok(UiComponent::Text {
                    value,
                    props,
                    span: start_span.to(end_span),
                })
            }
            "Button" => {
                self.expect(&TokenKind::LParen, "Expected '(' after 'Button'.")?;
                let label = self.parse_expression(0)?;
                self.expect(&TokenKind::RParen, "Expected ')' after Button label.")?;
                self.skip_newlines();
                self.expect(&TokenKind::LBrace, "Expected '{' after Button(...).")?;
                let mut props = Vec::new();
                let mut handler = None;
                loop {
                    self.skip_newlines();
                    if self.check(&TokenKind::RBrace) || self.is_at_end() {
                        break;
                    }
                    match self.peek_kind() {
                        TokenKind::Ident(name) if is_ui_property_name(name) => {
                            props.push(self.parse_ui_property()?);
                        }
                        TokenKind::Ident(name) if name == "on_click" => {
                            if handler.is_some() {
                                return Err(Diagnostic::error(
                                    "Syntax Error",
                                    self.file_name,
                                    self.current_span(),
                                    "A Button block may only contain one on_click handler.",
                                    None,
                                ));
                            }
                            handler = self.parse_ui_event_handler()?;
                        }
                        _ => {
                            return Err(Diagnostic::error(
                                "Syntax Error",
                                self.file_name,
                                self.current_span(),
                                "Expected a property, 'on_click', or '}' inside Button.",
                                None,
                            ));
                        }
                    }
                }
                let rbrace = self.expect(&TokenKind::RBrace, "Expected '}' to end Button.")?;
                Ok(UiComponent::Button {
                    label,
                    handler,
                    props,
                    span: start_span.to(rbrace.span),
                })
            }
            "TextField" | "Checkbox" => {
                let is_text_field = name == "TextField";
                self.expect(&TokenKind::LParen, "Expected '(' after component name.")?;
                let first = self.parse_expression(0)?;
                // Checkbox also takes a display label first:
                // Checkbox("Agree", checked). The one-argument form
                // Checkbox(checked) keeps working and shows the bound
                // variable's name as the label.
                let (label, bound) = if self.check(&TokenKind::Comma) {
                    if is_text_field {
                        return Err(Diagnostic::error(
                            "Syntax Error",
                            self.file_name,
                            self.current_span(),
                            "TextField takes one argument: TextField(name).",
                            None,
                        ));
                    }
                    self.advance();
                    let bound = self.parse_expression(0)?;
                    if self.check(&TokenKind::Comma) {
                        return Err(Diagnostic::error(
                            "Syntax Error",
                            self.file_name,
                            self.current_span(),
                            "Checkbox takes at most two arguments: Checkbox(\"label\", checked).",
                            None,
                        ));
                    }
                    (Some(first), bound)
                } else {
                    (None, first)
                };
                self.expect(&TokenKind::RParen, "Expected ')' after component argument.")?;
                self.skip_newlines();
                self.expect(&TokenKind::LBrace, "Expected '{' after component(...).")?;
                let handler = self.parse_ui_change_handler()?;
                let rbrace = self.expect(&TokenKind::RBrace, "Expected '}' to end component.")?;
                let span = start_span.to(rbrace.span);
                if is_text_field {
                    Ok(UiComponent::TextField {
                        bound,
                        handler,
                        span,
                    })
                } else {
                    Ok(UiComponent::Checkbox {
                        label,
                        bound,
                        handler,
                        span,
                    })
                }
            }
            "Spacer" | "Divider" => {
                // Bare `Spacer` / `Divider`, or an empty `Spacer {}` block.
                self.skip_newlines();
                let mut end_span = start_span;
                if self.check(&TokenKind::LBrace) {
                    self.advance();
                    self.skip_newlines();
                    let rbrace = self.expect(&TokenKind::RBrace, "Expected '}' after Spacer/Divider '{'.")?;
                    end_span = rbrace.span;
                }
                let span = start_span.to(end_span);
                if name == "Spacer" {
                    Ok(UiComponent::Spacer { span })
                } else {
                    Ok(UiComponent::Divider { span })
                }
            }
            "Image" => {
                self.expect(&TokenKind::LParen, "Expected '(' after 'Image'.")?;
                let source = self.parse_expression(0)?;
                let rparen =
                    self.expect(&TokenKind::RParen, "Expected ')' after Image argument.")?;
                Ok(UiComponent::Image {
                    source,
                    span: start_span.to(rparen.span),
                })
            }
            "ForEach" => {
                self.expect(&TokenKind::LParen, "Expected '(' after 'ForEach'.")?;
                let item = self.expect_identifier("loop item name")?;
                self.expect(&TokenKind::Comma, "Expected ',' after ForEach item name.")?;
                let index = self.expect_identifier("loop index name")?;
                // `in` is a plain identifier here, not a keyword.
                let in_tok = self
                    .expect_identifier("Expected 'in' after ForEach index name.")?;
                if in_tok.name != "in" {
                    return Err(Diagnostic::error(
                        "Syntax Error",
                        self.file_name,
                        in_tok.span,
                        format!(
                            "Expected 'in' after ForEach index name, found '{}'.",
                            in_tok.name
                        ),
                        Some("Write ForEach(item, i in items).".into()),
                    ));
                }
                let items = self.parse_expression(0)?;
                self.expect(&TokenKind::RParen, "Expected ')' after ForEach items.")?;
                self.skip_newlines();
                self.expect(&TokenKind::LBrace, "Expected '{' after ForEach(...).")?;
                let template = self.parse_ui_items()?;
                let rbrace = self.expect(&TokenKind::RBrace, "Expected '}' to end ForEach.")?;
                Ok(UiComponent::ForEach {
                    items,
                    item,
                    index,
                    template,
                    span: start_span.to(rbrace.span),
                })
            }
            "Tabs" => {
                self.expect(&TokenKind::LParen, "Expected '(' after 'Tabs'.")?;
                let bound = self.parse_expression(0)?;
                self.expect(
                    &TokenKind::Comma,
                    "Expected ',' between Tabs state and labels.",
                )?;
                let labels = self.parse_expression(0)?;
                let rparen =
                    self.expect(&TokenKind::RParen, "Expected ')' after Tabs labels.")?;
                Ok(UiComponent::Tabs {
                    bound,
                    labels,
                    span: start_span.to(rparen.span),
                })
            }
            _ => Err(Diagnostic::error(
                "Syntax Error",
                self.file_name,
                start_span,
                format!("Unknown component '{}'.", name),
                None,
            )),
        }
    }

    /// Inside a Button block: at most one `on_click { ... }`.
    fn parse_ui_event_handler(&mut self) -> Result<Option<UiEventHandler>, Diagnostic> {
        self.skip_newlines();
        if self.check(&TokenKind::RBrace) {
            return Ok(None);
        }
        match self.peek_kind() {
            TokenKind::Ident(name) if name == "on_click" => {
                self.advance();
                let body = self.parse_block()?;
                let span = body.span;
                Ok(Some(UiEventHandler { body, span }))
            }
            _ => Err(Diagnostic::error(
                "Syntax Error",
                self.file_name,
                self.current_span(),
                "Expected 'on_click' or '}' inside Button.",
                Some("A Button block may only contain an on_click handler.".into()),
            )),
        }
    }

    /// Inside a TextField/Checkbox block: at most one `on_change(v) { ... }`.
    fn parse_ui_change_handler(&mut self) -> Result<Option<UiChangeHandler>, Diagnostic> {
        self.skip_newlines();
        if self.check(&TokenKind::RBrace) {
            return Ok(None);
        }
        match self.peek_kind() {
            TokenKind::Ident(name) if name == "on_change" => {
                self.advance();
                self.expect(&TokenKind::LParen, "Expected '(' after 'on_change'.")?;
                let param = self.expect_identifier("event parameter name")?;
                self.expect(&TokenKind::RParen, "Expected ')' after on_change parameter.")?;
                let body = self.parse_block()?;
                let span = param.span.to(body.span);
                self.skip_newlines();
                if !self.check(&TokenKind::RBrace) {
                    return Err(Diagnostic::error(
                        "Syntax Error",
                        self.file_name,
                        self.current_span(),
                        "A TextField/Checkbox block may only contain one on_change handler.",
                        None,
                    ));
                }
                Ok(Some(UiChangeHandler { param, body, span }))
            }
            _ => Err(Diagnostic::error(
                "Syntax Error",
                self.file_name,
                self.current_span(),
                "Expected 'on_change' or '}' inside TextField/Checkbox.",
                Some("A TextField/Checkbox block may only contain an on_change handler.".into()),
            )),
        }
    }

    fn expect_string(&mut self, context: &str) -> Result<(String, Span), Diagnostic> {
        let tok = self.advance();
        if let TokenKind::Str(value) = tok.kind {
            Ok((value, tok.span))
        } else {
            Err(Diagnostic::error(
                "Syntax Error",
                self.file_name,
                tok.span,
                format!("Expected {}, found '{:?}'.", context, tok.kind),
                None,
            ))
        }
    }

    fn parse_expression(&mut self, min_precedence: u8) -> Result<Expr, Diagnostic> {
        self.enter()?;
        let result = self.parse_expression_inner(min_precedence);
        self.leave();
        result
    }

    fn parse_expression_inner(&mut self, min_precedence: u8) -> Result<Expr, Diagnostic> {
        let mut left = self.parse_unary()?;

        loop {
            let (op, precedence) = match self.peek_binary_op() {
                Some((op, prec)) if prec >= min_precedence => (op, prec),
                _ => break,
            };

            self.advance();
            let right = self.parse_expression(precedence + 1)?;
            let span = left.span().to(right.span());

            left = Expr::Binary {
                left: Box::new(left),
                op,
                right: Box::new(right),
                span,
            };
        }

        Ok(left)
    }

    fn parse_unary(&mut self) -> Result<Expr, Diagnostic> {
        self.enter()?;
        let result = self.parse_unary_inner();
        self.leave();
        result
    }

    fn parse_unary_inner(&mut self) -> Result<Expr, Diagnostic> {
        if self.match_token(&TokenKind::Minus) {
            let op_span = self.previous_span();
            let expr = self.parse_unary()?;
            let span = op_span.to(expr.span());
            return Ok(Expr::Unary {
                op: UnaryOp::Negate,
                expr: Box::new(expr),
                span,
            });
        }

        if self.match_token(&TokenKind::Not) {
            let op_span = self.previous_span();
            let expr = self.parse_unary()?;
            let span = op_span.to(expr.span());
            return Ok(Expr::Unary {
                op: UnaryOp::Not,
                expr: Box::new(expr),
                span,
            });
        }

        self.parse_postfix()
    }

    /// Postfix field access and indexing: `p.x`, `player.pos.x`,
    /// `make_point().x`, `a[0]`, `a[0][1]`, `f()[0]`. Binds tighter than
    /// unary operators, so `-a[0]` is `-(a[0])`.
    fn parse_postfix(&mut self) -> Result<Expr, Diagnostic> {
        let mut expr = self.parse_primary()?;
        loop {
            if self.check(&TokenKind::Dot) {
                // `Shape.Circle(2.0)`: a bare name, a dot, a variant
                // name and call parentheses read as an enum value.
                // The same shape on a variable (`p.x(1)`) also reads
                // this way; the analyzer rejects it there, because
                // only an enum name may stand before the dot.
                if let Expr::Variable { name } = &expr {
                    let saved = self.cursor;
                    self.advance(); // '.'
                    if let TokenKind::Ident(variant_name) = self.peek_kind().clone() {
                        let variant_tok = self.advance();
                        if self.match_token(&TokenKind::LParen) {
                            let mut args = Vec::new();
                            if !self.check(&TokenKind::RParen) {
                                loop {
                                    args.push(self.parse_expression(0)?);
                                    if self.match_token(&TokenKind::Comma) {
                                        continue;
                                    }
                                    break;
                                }
                            }
                            let rparen = self.expect(
                                &TokenKind::RParen,
                                "Expected ')' after enum value arguments.",
                            )?;
                            let span = name.span.to(rparen.span);
                            expr = Expr::EnumLit {
                                enum_name: name.clone(),
                                type_args: Vec::new(),
                                variant: Ident {
                                    name: variant_name,
                                    span: variant_tok.span,
                                },
                                args,
                                has_parens: true,
                                span,
                            };
                            continue;
                        }
                    }
                    self.cursor = saved;
                }
                self.advance();
                let field = self.expect_identifier("field name")?;
                let span = expr.span().to(field.span);
                expr = Expr::Field {
                    base: Box::new(expr),
                    field,
                    span,
                };
            } else if self.match_token(&TokenKind::LBracket) {
                let index = self.parse_expression(0)?;
                let rbracket =
                    self.expect(&TokenKind::RBracket, "Expected ']' after index.")?;
                let span = expr.span().to(rbracket.span);
                expr = Expr::Index {
                    base: Box::new(expr),
                    index: Box::new(index),
                    span,
                };
            } else {
                break;
            }
        }
        Ok(expr)
    }

    fn parse_primary(&mut self) -> Result<Expr, Diagnostic> {
        let tok = self.advance();
        match tok.kind {
            TokenKind::Int(val) => Ok(Expr::Literal {
                lit: Literal::Int(val),
                span: tok.span,
            }),
            TokenKind::Float(val) => Ok(Expr::Literal {
                lit: Literal::Float(val),
                span: tok.span,
            }),
            TokenKind::Str(val) => Ok(Expr::Literal {
                lit: Literal::Str(val),
                span: tok.span,
            }),
            TokenKind::Bool(val) => Ok(Expr::Literal {
                lit: Literal::Bool(val),
                span: tok.span,
            }),
            TokenKind::Ident(name) => {
                let ident = Ident {
                    name,
                    span: tok.span,
                };

                // `Option<Int>.None`: explicit type arguments on an
                // enum value. The shape is tried speculatively and
                // rewound on failure, so `a < b` stays a comparison.
                if self.check(&TokenKind::Less) {
                    let saved = self.cursor;
                    if let Some(lit) = self.try_parse_typed_enum_lit(&ident) {
                        return Ok(lit);
                    }
                    self.cursor = saved;
                }

                if self.match_token(&TokenKind::LParen) {
                    let mut args = Vec::new();
                    if !self.check(&TokenKind::RParen) {
                        loop {
                            let arg = self.parse_expression(0)?;
                            args.push(arg);
                            if self.match_token(&TokenKind::Comma) {
                                continue;
                            }
                            break;
                        }
                    }
                    let rparen =
                        self.expect(&TokenKind::RParen, "Expected ')' after call arguments.")?;
                    let span = ident.span.to(rparen.span);

                    Ok(Expr::Call {
                        callee: ident,
                        args,
                        span,
                    })
                } else if self.check(&TokenKind::LBrace) {
                    // Struct literal: `Point { x: 10, y: 20 }`. Fields are
                    // `name: value`, separated by commas or newlines. But a
                    // `{` after an identifier can also open a block
                    // (`repeat n { ... }`): only a `{` followed by `field:`
                    // (or an empty `{}`) is a literal. Otherwise the
                    // identifier is a plain variable and the `{` belongs
                    // to the enclosing construct.
                    let saved = self.cursor;
                    self.advance();
                    self.skip_newlines();
                    let is_literal = (self.check(&TokenKind::RBrace)
                        && !self.suppress_empty_struct_lit)
                        || (matches!(self.peek_kind(), TokenKind::Ident(_))
                            && self.peek_next_kind() == Some(&TokenKind::Colon));
                    if !is_literal {
                        self.cursor = saved;
                        return Ok(Expr::Variable { name: ident });
                    }
                    let mut fields = Vec::new();
                    loop {
                        self.skip_newlines();
                        if self.check(&TokenKind::RBrace) {
                            break;
                        }
                        let field = self.expect_identifier("field name")?;
                        self.expect(&TokenKind::Colon, "Expected ':' after field name.")?;
                        let value = self.parse_expression(0)?;
                        fields.push((field, value));
                        self.skip_newlines();
                        if self.match_token(&TokenKind::Comma) {
                            continue;
                        }
                    }
                    let rbrace = self.expect(
                        &TokenKind::RBrace,
                        "Expected '}' to end the struct literal.",
                    )?;
                    let span = ident.span.to(rbrace.span);
                    Ok(Expr::StructLit {
                        name: ident,
                        fields,
                        span,
                    })
                } else {
                    Ok(Expr::Variable { name: ident })
                }
            }
            TokenKind::LParen => {
                let expr = self.parse_expression(0)?;
                self.expect(
                    &TokenKind::RParen,
                    "Expected ')' after grouping expression.",
                )?;
                Ok(expr)
            }
            TokenKind::LBracket => {
                let mut elements = Vec::new();
                if !self.check(&TokenKind::RBracket) {
                    loop {
                        elements.push(self.parse_expression(0)?);
                        if self.match_token(&TokenKind::Comma) {
                            continue;
                        }
                        break;
                    }
                }
                let rbracket = self.expect(
                    &TokenKind::RBracket,
                    "Expected ']' after array literal.",
                )?;
                let span = tok.span.to(rbracket.span);
                Ok(Expr::Array { elements, span })
            }
            _ => Err(Diagnostic::error(
                "Syntax Error",
                self.file_name,
                tok.span,
                format!("Unexpected token '{:?}' in expression.", tok.kind),
                Some("Check your expression syntax.".into()),
            )),
        }
    }

    /// Try to read `<Type, ...>.Variant` or `<Type, ...>.Variant(args)`
    /// after an identifier, as an enum value with explicit type
    /// arguments. Returns None (leaving the caller to rewind) when the
    /// shape does not match, so comparisons are unaffected.
    fn try_parse_typed_enum_lit(&mut self, ident: &Ident) -> Option<Expr> {
        if !self.match_token(&TokenKind::Less) {
            return None;
        }
        let mut type_args = Vec::new();
        loop {
            type_args.push(self.parse_type_expr().ok()?);
            if self.match_token(&TokenKind::Comma) {
                continue;
            }
            break;
        }
        if !self.match_token(&TokenKind::Greater) {
            return None;
        }
        if !self.match_token(&TokenKind::Dot) {
            return None;
        }
        let variant = match self.peek_kind().clone() {
            TokenKind::Ident(name) => {
                let tok = self.advance();
                Ident {
                    name,
                    span: tok.span,
                }
            }
            _ => return None,
        };
        let mut args = Vec::new();
        let mut has_parens = false;
        let mut span = ident.span.to(variant.span);
        if self.match_token(&TokenKind::LParen) {
            has_parens = true;
            if !self.check(&TokenKind::RParen) {
                loop {
                    args.push(self.parse_expression(0).ok()?);
                    if self.match_token(&TokenKind::Comma) {
                        continue;
                    }
                    break;
                }
            }
            let rparen = self.expect(&TokenKind::RParen, "Expected ')' after enum value arguments.").ok()?;
            span = ident.span.to(rparen.span);
        }
        Some(Expr::EnumLit {
            enum_name: ident.clone(),
            type_args,
            variant,
            args,
            has_parens,
            span,
        })
    }

    fn peek_binary_op(&self) -> Option<(BinaryOp, u8)> {
        match self.peek_kind() {
            TokenKind::Or => Some((BinaryOp::Or, 1)),
            TokenKind::And => Some((BinaryOp::And, 2)),
            TokenKind::EqEqual => Some((BinaryOp::Equal, 3)),
            TokenKind::NotEqual => Some((BinaryOp::NotEqual, 3)),
            TokenKind::Less => Some((BinaryOp::Less, 4)),
            TokenKind::LessEq => Some((BinaryOp::LessEq, 4)),
            TokenKind::Greater => Some((BinaryOp::Greater, 4)),
            TokenKind::GreaterEq => Some((BinaryOp::GreaterEq, 4)),
            TokenKind::Plus => Some((BinaryOp::Add, 5)),
            TokenKind::Minus => Some((BinaryOp::Sub, 5)),
            TokenKind::Star => Some((BinaryOp::Mul, 6)),
            TokenKind::Slash => Some((BinaryOp::Div, 6)),
            TokenKind::Percent => Some((BinaryOp::Mod, 6)),
            _ => None,
        }
    }

    fn expect_identifier(&mut self, context: &str) -> Result<Ident, Diagnostic> {
        let tok = self.advance();
        if let TokenKind::Ident(name) = tok.kind {
            Ok(Ident {
                name,
                span: tok.span,
            })
        } else {
            Err(Diagnostic::error(
                "Syntax Error",
                self.file_name,
                tok.span,
                format!("Expected {}, found '{:?}'.", context, tok.kind),
                None,
            ))
        }
    }

    fn expect(&mut self, kind: &TokenKind, msg: &str) -> Result<Token, Diagnostic> {
        if self.check(kind) {
            Ok(self.advance())
        } else {
            let span = self.current_span();
            Err(Diagnostic::error(
                "Syntax Error",
                self.file_name,
                span,
                msg,
                None,
            ))
        }
    }

    /// Enter one level of syntactic nesting, rejecting programs
    /// nested past MAX_NESTING_DEPTH with a diagnostic instead of
    /// overflowing the compiler's stack.
    fn enter(&mut self) -> Result<(), Diagnostic> {
        self.depth += 1;
        if self.depth > MAX_NESTING_DEPTH {
            self.depth -= 1;
            return Err(Diagnostic::error(
                "Syntax Error",
                self.file_name,
                self.current_span(),
                format!(
                    "This program is nested too deeply (over {} levels).",
                    MAX_NESTING_DEPTH
                ),
                Some(
                    "Split the expression or block into smaller pieces,                      for example with intermediate variables."
                        .into(),
                ),
            ));
        }
        Ok(())
    }

    fn leave(&mut self) {
        self.depth -= 1;
    }

    /// Reject a syntax tree deeper than MAX_TREE_DEPTH. Iterative
    /// (explicit stack), because measuring a deep tree recursively
    /// would overflow on exactly the programs this exists to catch.
    fn check_tree_depth(&self, statements: &[Stmt]) -> Result<(), Diagnostic> {
        enum Node<'a> {
            Stmt(&'a Stmt),
            Expr(&'a Expr),
            Block(&'a Block),
            UiApp(&'a UiApp),
            UiItem(&'a UiItem),
            UiComponent(&'a UiComponent),
        }
        fn node_span(node: &Node) -> Span {
            match node {
                Node::Stmt(stmt) => stmt.span(),
                Node::Expr(expr) => expr.span(),
                Node::Block(block) => block.span,
                Node::UiApp(app) => app.span,
                Node::UiComponent(comp) => comp.span(),
                Node::UiItem(item) => match item {
                    UiItem::Property(prop) => prop.span,
                    UiItem::Component(comp) => comp.span(),
                    UiItem::EventHandler(handler) => handler.span,
                    UiItem::ChangeHandler(handler) => handler.span,
                },
            }
        }
        let mut stack: Vec<(Node, usize)> =
            statements.iter().map(|stmt| (Node::Stmt(stmt), 1)).collect();
        while let Some((node, depth)) = stack.pop() {
            if depth > MAX_TREE_DEPTH {
                return Err(Diagnostic::error(
                    "Syntax Error",
                    self.file_name,
                    node_span(&node),
                    format!(
                        "This program is nested too deeply (over {} levels).",
                        MAX_TREE_DEPTH
                    ),
                    Some(
                        "Split the expression into smaller pieces,                          for example with intermediate variables."
                            .into(),
                    ),
                ));
            }
            let child = depth + 1;
            match node {
                Node::Stmt(stmt) => match stmt {
                    Stmt::Let { value, .. }
                    | Stmt::Var { value, .. }
                    | Stmt::Const { value, .. } => stack.push((Node::Expr(value), child)),
                    Stmt::Assign { target, value, .. } => {
                        stack.push((Node::Expr(target), child));
                        stack.push((Node::Expr(value), child));
                    }
                    Stmt::Action { body, .. } => stack.push((Node::Block(body), child)),
                    Stmt::If {
                        condition,
                        then_branch,
                        else_branch,
                        ..
                    } => {
                        stack.push((Node::Expr(condition), child));
                        stack.push((Node::Block(then_branch), child));
                        if let Some(block) = else_branch {
                            stack.push((Node::Block(block), child));
                        }
                    }
                    Stmt::While { condition, body, .. } => {
                        stack.push((Node::Expr(condition), child));
                        stack.push((Node::Block(body), child));
                    }
                    Stmt::Repeat { count, body, .. } => {
                        stack.push((Node::Expr(count), child));
                        stack.push((Node::Block(body), child));
                    }
                    Stmt::For { iterable, body, .. } => {
                        stack.push((Node::Expr(iterable), child));
                        stack.push((Node::Block(body), child));
                    }
                    Stmt::Return { value, .. } => {
                        if let Some(value) = value {
                            stack.push((Node::Expr(value), child));
                        }
                    }
                    Stmt::UiApp { app, .. } => stack.push((Node::UiApp(app), child)),
                    Stmt::Expr(expr) => stack.push((Node::Expr(expr), child)),
                    Stmt::Match { target, arms, .. } => {
                        stack.push((Node::Expr(target), child));
                        for arm in arms {
                            stack.push((Node::Block(&arm.body), child));
                        }
                    }
                    Stmt::Import { .. }
                    | Stmt::StructDecl { .. }
                    | Stmt::EnumDecl { .. }
                    | Stmt::Break { .. }
                    | Stmt::Continue { .. } => {}
                },
                Node::Expr(expr) => match expr {
                    Expr::Unary { expr, .. } => stack.push((Node::Expr(expr), child)),
                    Expr::Binary { left, right, .. } => {
                        stack.push((Node::Expr(left), child));
                        stack.push((Node::Expr(right), child));
                    }
                    Expr::Call { args, .. } => {
                        for arg in args {
                            stack.push((Node::Expr(arg), child));
                        }
                    }
                    Expr::StructLit { fields, .. } => {
                        for (_, value) in fields {
                            stack.push((Node::Expr(value), child));
                        }
                    }
                    Expr::Field { base, .. } => stack.push((Node::Expr(base), child)),
                    Expr::Array { elements, .. } => {
                        for element in elements {
                            stack.push((Node::Expr(element), child));
                        }
                    }
                    Expr::Index { base, index, .. } => {
                        stack.push((Node::Expr(base), child));
                        stack.push((Node::Expr(index), child));
                    }
                    Expr::EnumLit { args, .. } => {
                        for arg in args {
                            stack.push((Node::Expr(arg), child));
                        }
                    }
                    Expr::Literal { .. } | Expr::Variable { .. } => {}
                },
                Node::Block(block) => {
                    for stmt in &block.statements {
                        stack.push((Node::Stmt(stmt), child));
                    }
                }
                Node::UiApp(app) => {
                    for state in &app.states {
                        stack.push((Node::Expr(&state.value), child));
                    }
                    if let Some(window) = &app.window {
                        for item in &window.items {
                            stack.push((Node::UiItem(item), child));
                        }
                    }
                }
                Node::UiItem(item) => match item {
                    UiItem::Property(prop) => {
                        for arg in &prop.args {
                            stack.push((Node::Expr(arg), child));
                        }
                    }
                    UiItem::Component(comp) => {
                        stack.push((Node::UiComponent(comp), child))
                    }
                    UiItem::EventHandler(handler) => {
                        stack.push((Node::Block(&handler.body), child))
                    }
                    UiItem::ChangeHandler(handler) => {
                        stack.push((Node::Block(&handler.body), child))
                    }
                },
                Node::UiComponent(comp) => match comp {
                    UiComponent::Layout { items, .. } => {
                        for item in items {
                            stack.push((Node::UiItem(item), child));
                        }
                    }
                    UiComponent::Text { value, props, .. } => {
                        stack.push((Node::Expr(value), child));
                        for prop in props {
                            for arg in &prop.args {
                                stack.push((Node::Expr(arg), child));
                            }
                        }
                    }
                    UiComponent::Button { label, handler, .. } => {
                        stack.push((Node::Expr(label), child));
                        if let Some(handler) = handler {
                            stack.push((Node::Block(&handler.body), child));
                        }
                    }
                    UiComponent::TextField { bound, handler, .. } => {
                        stack.push((Node::Expr(bound), child));
                        if let Some(handler) = handler {
                            stack.push((Node::Block(&handler.body), child));
                        }
                    }
                    UiComponent::Checkbox {
                        label,
                        bound,
                        handler,
                        ..
                    } => {
                        if let Some(label) = label {
                            stack.push((Node::Expr(label), child));
                        }
                        stack.push((Node::Expr(bound), child));
                        if let Some(handler) = handler {
                            stack.push((Node::Block(&handler.body), child));
                        }
                    }
                    UiComponent::Image { source, .. } => {
                        stack.push((Node::Expr(source), child))
                    }
                    UiComponent::ForEach { items, template, .. } => {
                        stack.push((Node::Expr(items), child));
                        for item in template {
                            stack.push((Node::UiItem(item), child));
                        }
                    }
                    UiComponent::If {
                        cond,
                        then_items,
                        else_items,
                        ..
                    } => {
                        stack.push((Node::Expr(cond), child));
                        for item in then_items.iter().chain(else_items.iter()) {
                            stack.push((Node::UiItem(item), child));
                        }
                    }
                    UiComponent::Tabs { bound, labels, .. } => {
                        stack.push((Node::Expr(bound), child));
                        stack.push((Node::Expr(labels), child));
                    }
                    UiComponent::Spacer { .. } | UiComponent::Divider { .. } => {}
                },
            }
        }
        Ok(())
    }

    fn match_token(&mut self, kind: &TokenKind) -> bool {
        if self.check(kind) {
            self.advance();
            true
        } else {
            false
        }
    }

    fn check(&self, kind: &TokenKind) -> bool {
        if self.is_at_end() {
            return matches!(kind, TokenKind::Eof);
        }
        self.peek_kind() == kind
    }

    fn advance(&mut self) -> Token {
        if !self.is_at_end() {
            self.cursor += 1;
        }
        self.previous_token()
    }

    fn is_at_end(&self) -> bool {
        matches!(self.peek_kind(), TokenKind::Eof)
    }

    fn peek_kind(&self) -> &TokenKind {
        &self.tokens.get(self.cursor).unwrap().kind
    }

    fn peek_next_kind(&self) -> Option<&TokenKind> {
        self.tokens.get(self.cursor + 1).map(|t| &t.kind)
    }

    fn current_span(&self) -> Span {
        self.tokens.get(self.cursor).unwrap().span
    }

    fn previous_token(&self) -> Token {
        // Before the first advance there is no previous token; the
        // current one is the only sensible answer (and indexing with
        // cursor - 1 would underflow).
        let index = self.cursor.saturating_sub(1);
        self.tokens.get(index).unwrap().clone()
    }

    fn previous_span(&self) -> Span {
        self.previous_token().span
    }

    fn skip_newlines(&mut self) {
        while self.match_token(&TokenKind::Newline) {}
    }
}

enum DeclKind {
    Let,
    Var,
    Const,
}

/// Property names from spec section 4 (common + Window-only).
fn is_ui_property_name(name: &str) -> bool {
    matches!(
        name,
        "width"
            | "height"
            | "padding"
            | "margin"
            | "spacing"
            | "background" | "color" | "font_size" | "bold"
            | "align"
            | "visible"
            | "title"
            | "size"
    )
}

fn is_ui_component_name(name: &str) -> bool {
    matches!(
        name,
        "Column"
            | "Row"
            | "Container"
            | "Scroll"
            | "Text"
            | "Button"
            | "TextField"
            | "Checkbox"
            | "Spacer"
            | "Divider"
            | "Image"
            | "ForEach"
            | "Tabs"
    )
}
