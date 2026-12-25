//! Conservative action inlining (Phase 1, fix 6).
//!
//! A call to a tiny action is replaced by the action's own return
//! expression, with its parameters substituted by the call's arguments.
//! The transformed program is re-analyzed from scratch, so the types,
//! bindings and call targets the backends consume always describe the
//! code that is actually generated; the backends themselves do not
//! change, so no backend can be broken by inlining.
//!
//! Eligibility is deliberately narrow, so the substitution cannot change
//! semantics:
//! * the action body is exactly one valued `return <expr>` statement
//!   (no locals, no statements, no bare return — a Void action called
//!   as a statement is not inlined);
//! * the return expression contains no call at all (so no recursion, no
//!   nested call, and no side effect inside the body);
//! * the return expression only references the action's parameters (no
//!   top-level variable, so no name can be captured by the caller's
//!   scope — the body is a closed expression over its parameters);
//! * each parameter is referenced at most once, and the references
//!   appear in definition order (left-to-right). Each argument is
//!   therefore evaluated exactly once, and in the same order as the
//!   original call evaluated its arguments.
//!
//! Calls the rules reject simply stay calls. In particular an action
//! whose body uses its parameters in the other order (`b - a`), or
//! reuses one (`a + a`), or reads a global, is left alone.

use super::AnalyzedProgram;
use crate::span::Span;
use crate::syntax::ast::{
    Block, Expr, Program, Stmt, UiApp, UiComponent, UiItem,
};
use std::collections::HashMap;

/// An action overload whose calls may be replaced by its own return
/// expression.
#[derive(Clone)]
struct Candidate {
    /// The return expression, cloned from the action definition.
    body: Expr,
    /// Parameter names, in definition order.
    params: Vec<String>,
}

/// True when `expr` contains a call anywhere (a call is a side effect
/// and a possible recursion, so a body containing one is never inlined).
fn expr_has_call(expr: &Expr) -> bool {
    match expr {
        Expr::Literal { .. } | Expr::Variable { .. } => false,
        Expr::Unary { expr: inner, .. } => expr_has_call(inner),
        Expr::Binary { left, right, .. } => expr_has_call(left) || expr_has_call(right),
        Expr::Call { .. } => true,
        Expr::StructLit { fields, .. } => fields.iter().any(|(_, e)| expr_has_call(e)),
        Expr::EnumLit { args, .. } => args.iter().any(expr_has_call),
        Expr::Field { base, .. } => expr_has_call(base),
        Expr::Array { elements, .. } => elements.iter().any(expr_has_call),
        Expr::Index { base, index, .. } => expr_has_call(base) || expr_has_call(index),
    }
}

/// Collect the parameter references of `expr` in evaluation order
/// (left to right), as indices into `params`. Returns false when `expr`
/// references a variable that is not one of the parameters.
fn collect_param_refs(expr: &Expr, params: &[String], refs: &mut Vec<usize>) -> bool {
    match expr {
        Expr::Literal { .. } => true,
        Expr::Variable { name } => match params.iter().position(|p| p == &name.name) {
            Some(i) => {
                refs.push(i);
                true
            }
            None => false,
        },
        Expr::Unary { expr: inner, .. } => collect_param_refs(inner, params, refs),
        Expr::Binary { left, right, .. } => {
            collect_param_refs(left, params, refs) && collect_param_refs(right, params, refs)
        }
        // Unreachable: `expr_has_call` already excluded calls. Reject
        // defensively rather than inlining something unexamined.
        Expr::Call { .. } => false,
        Expr::StructLit { fields, .. } => fields
            .iter()
            .all(|(_, e)| collect_param_refs(e, params, refs)),
        Expr::EnumLit { args, .. } => args
            .iter()
            .all(|e| collect_param_refs(e, params, refs)),
        Expr::Field { base, .. } => collect_param_refs(base, params, refs),
        Expr::Array { elements, .. } => elements
            .iter()
            .all(|e| collect_param_refs(e, params, refs)),
        Expr::Index { base, index, .. } => {
            collect_param_refs(base, params, refs) && collect_param_refs(index, params, refs)
        }
    }
}

/// The inlining candidate for one action overload, if its body qualifies.
fn candidate_for(params: &[String], body: &Block) -> Option<Candidate> {
    if body.statements.len() != 1 {
        return None;
    }
    let Stmt::Return {
        value: Some(expr), ..
    } = &body.statements[0]
    else {
        return None;
    };
    if expr_has_call(expr) {
        return None;
    }
    let mut refs: Vec<usize> = Vec::new();
    if !collect_param_refs(expr, params, &mut refs) {
        return None;
    }
    // Strictly increasing indices: each parameter at most once, and the
    // references in definition order, so arguments are evaluated exactly
    // once and in the same order as the original call.
    if !refs.windows(2).all(|w| w[0] < w[1]) {
        return None;
    }
    Some(Candidate {
        body: expr.clone(),
        params: params.to_vec(),
    })
}

/// The body expression with each parameter reference replaced by the
/// corresponding argument expression (cloned). Each argument is cloned
/// at most once: eligibility guarantees each parameter is used at most
/// once.
fn substitute(expr: &Expr, params: &[String], args: &[Expr]) -> Expr {
    match expr {
        Expr::Variable { name } => match params.iter().position(|p| p == &name.name) {
            Some(i) => args[i].clone(),
            // Unreachable: eligibility guarantees only parameters occur.
            None => expr.clone(),
        },
        Expr::Literal { lit, span } => Expr::Literal {
            lit: lit.clone(),
            span: *span,
        },
        Expr::Unary { op, expr: inner, span } => Expr::Unary {
            op: op.clone(),
            expr: Box::new(substitute(inner, params, args)),
            span: *span,
        },
        Expr::Binary {
            left,
            op,
            right,
            span,
        } => Expr::Binary {
            left: Box::new(substitute(left, params, args)),
            op: op.clone(),
            right: Box::new(substitute(right, params, args)),
            span: *span,
        },
        // Unreachable: a candidate body contains no call.
        Expr::Call { .. } => expr.clone(),
        Expr::StructLit { name, fields, span } => Expr::StructLit {
            name: name.clone(),
            fields: fields
                .iter()
                .map(|(f, e)| (f.clone(), substitute(e, params, args)))
                .collect(),
            span: *span,
        },
        Expr::EnumLit {
            enum_name,
            type_args,
            variant,
            args: lit_args,
            has_parens,
            span,
        } => Expr::EnumLit {
            enum_name: enum_name.clone(),
            type_args: type_args.clone(),
            variant: variant.clone(),
            args: lit_args
                .iter()
                .map(|e| substitute(e, params, args))
                .collect(),
            has_parens: *has_parens,
            span: *span,
        },
        Expr::Field { base, field, span } => Expr::Field {
            base: Box::new(substitute(base, params, args)),
            field: field.clone(),
            span: *span,
        },
        Expr::Array { elements, span } => Expr::Array {
            elements: elements
                .iter()
                .map(|e| substitute(e, params, args))
                .collect(),
            span: *span,
        },
        Expr::Index { base, index, span } => Expr::Index {
            base: Box::new(substitute(base, params, args)),
            index: Box::new(substitute(index, params, args)),
            span: *span,
        },
    }
}

/// Collect the inlining candidates of a program: (action name, overload
/// index in definition order) -> candidate.
fn collect_candidates(program: &Program) -> HashMap<(String, usize), Candidate> {
    let mut indices: HashMap<String, usize> = HashMap::new();
    let mut candidates: HashMap<(String, usize), Candidate> = HashMap::new();
    for stmt in &program.statements {
        if let Stmt::Action {
            name, params, body, ..
        } = stmt
        {
            let index = *indices.entry(name.name.clone()).or_insert(0);
            indices.insert(name.name.clone(), index + 1);
            let param_names: Vec<String> =
                params.iter().map(|p| p.name.clone()).collect();
            if let Some(cand) = candidate_for(&param_names, body) {
                candidates.insert((name.name.clone(), index), cand);
            }
        }
    }
    candidates
}

/// The post-order walker that replaces eligible calls in place.
struct Inliner<'a> {
    candidates: &'a HashMap<(String, usize), Candidate>,
    call_targets: &'a HashMap<Span, usize>,
    changed: bool,
}

impl<'a> Inliner<'a> {
    fn inline_expr(&mut self, expr: &mut Expr) {
        // Children first (post-order): calls nested in the arguments
        // are inlined before the call itself is replaced.
        match expr {
            Expr::Literal { .. } | Expr::Variable { .. } => {}
            Expr::Unary { expr: inner, .. } => self.inline_expr(inner),
            Expr::Binary { left, right, .. } => {
                self.inline_expr(left);
                self.inline_expr(right);
            }
            Expr::Call { args, .. } => {
                for arg in args.iter_mut() {
                    self.inline_expr(arg);
                }
            }
            Expr::StructLit { fields, .. } => {
                for (_, e) in fields.iter_mut() {
                    self.inline_expr(e);
                }
            }
            Expr::EnumLit { args, .. } => {
                for e in args.iter_mut() {
                    self.inline_expr(e);
                }
            }
            Expr::Field { base, .. } => self.inline_expr(base),
            Expr::Array { elements, .. } => {
                for e in elements.iter_mut() {
                    self.inline_expr(e);
                }
            }
            Expr::Index { base, index, .. } => {
                self.inline_expr(base);
                self.inline_expr(index);
            }
        }
        // Then the node itself: a call to an eligible action becomes
        // the action's return expression with its arguments substituted.
        let replacement = match expr {
            Expr::Call {
                callee, args, span, ..
            } => {
                let target = self.call_targets.get(span).copied();
                target
                    .and_then(|t| self.candidates.get(&(callee.name.clone(), t)))
                    .map(|cand| {
                        // The inlined body has no frame of its own, so
                        // its nodes take the call site's span: a runtime
                        // error inside it then reports the line (and
                        // file) the user actually called from, instead
                        // of the definition's line paired with the
                        // caller's file. Substituted arguments keep
                        // their own spans.
                        let mut body = cand.body.clone();
                        restamp(&mut body, *span);
                        substitute(&body, &cand.params, args)
                    })
            }
            _ => None,
        };
        if let Some(inlined) = replacement {
            *expr = inlined;
            self.changed = true;
        }
    }

    fn inline_block(&mut self, block: &mut Block) {
        for stmt in block.statements.iter_mut() {
            self.inline_stmt(stmt);
        }
    }

    fn inline_stmt(&mut self, stmt: &mut Stmt) {
        match stmt {
            Stmt::Import { .. } | Stmt::StructDecl { .. } | Stmt::EnumDecl { .. } => {}
            Stmt::Match { target, arms, .. } => {
                self.inline_expr(target);
                for arm in arms.iter_mut() {
                    self.inline_block(&mut arm.body);
                }
            }
            Stmt::Let { value, .. } | Stmt::Var { value, .. } | Stmt::Const { value, .. } => {
                self.inline_expr(value);
            }
            Stmt::Assign { target, value, .. } => {
                self.inline_expr(target);
                self.inline_expr(value);
            }
            Stmt::Action { body, .. } => self.inline_block(body),
            Stmt::If {
                condition,
                then_branch,
                else_branch,
                ..
            } => {
                self.inline_expr(condition);
                self.inline_block(then_branch);
                if let Some(branch) = else_branch {
                    self.inline_block(branch);
                }
            }
            Stmt::While {
                condition, body, ..
            } => {
                self.inline_expr(condition);
                self.inline_block(body);
            }
            Stmt::Repeat { count, body, .. } => {
                self.inline_expr(count);
                self.inline_block(body);
            }
            Stmt::For { iterable, body, .. } => {
                self.inline_expr(iterable);
                self.inline_block(body);
            }
            Stmt::Break { .. } | Stmt::Continue { .. } => {}
            Stmt::Return { value, .. } => {
                if let Some(e) = value {
                    self.inline_expr(e);
                }
            }
            Stmt::UiApp { app, .. } => self.inline_ui_app(app),
            Stmt::Expr(expr) => self.inline_expr(expr),
        }
    }

    fn inline_ui_app(&mut self, app: &mut UiApp) {
        for state in app.states.iter_mut() {
            self.inline_expr(&mut state.value);
        }
        if let Some(window) = app.window.as_mut() {
            for item in window.items.iter_mut() {
                self.inline_ui_item(item);
            }
        }
    }

    fn inline_ui_item(&mut self, item: &mut UiItem) {
        match item {
            UiItem::Property(prop) => {
                for arg in prop.args.iter_mut() {
                    self.inline_expr(arg);
                }
            }
            UiItem::Component(comp) => self.inline_ui_component(comp),
            UiItem::EventHandler(handler) => self.inline_block(&mut handler.body),
            UiItem::ChangeHandler(handler) => self.inline_block(&mut handler.body),
        }
    }

    fn inline_ui_component(&mut self, comp: &mut UiComponent) {
        match comp {
            UiComponent::Layout { items, .. } => {
                for item in items.iter_mut() {
                    self.inline_ui_item(item);
                }
            }
            UiComponent::Text { value, props, .. } => {
                self.inline_expr(value);
                for prop in props.iter_mut() {
                    for arg in prop.args.iter_mut() {
                        self.inline_expr(arg);
                    }
                }
            }
            UiComponent::Button {
                label,
                handler,
                props,
                ..
            } => {
                self.inline_expr(label);
                for prop in props.iter_mut() {
                    for arg in prop.args.iter_mut() {
                        self.inline_expr(arg);
                    }
                }
                if let Some(h) = handler {
                    self.inline_block(&mut h.body);
                }
            }
            UiComponent::TextField { bound, handler, .. } => {
                self.inline_expr(bound);
                if let Some(h) = handler {
                    self.inline_block(&mut h.body);
                }
            }
            UiComponent::Checkbox {
                label,
                bound,
                handler,
                ..
            } => {
                if let Some(label) = label {
                    self.inline_expr(label);
                }
                self.inline_expr(bound);
                if let Some(h) = handler {
                    self.inline_block(&mut h.body);
                }
            }
            UiComponent::Spacer { .. } | UiComponent::Divider { .. } => {}
            UiComponent::Image { source, .. } => self.inline_expr(source),
            UiComponent::ForEach {
                items, template, ..
            } => {
                self.inline_expr(items);
                for t in template.iter_mut() {
                    self.inline_ui_item(t);
                }
            }
            UiComponent::If {
                cond,
                then_items,
                else_items,
                ..
            } => {
                self.inline_expr(cond);
                for item in then_items.iter_mut().chain(else_items.iter_mut()) {
                    self.inline_ui_item(item);
                }
            }
            UiComponent::Tabs { bound, labels, .. } => {
                self.inline_expr(bound);
                self.inline_expr(labels);
            }
        }
    }
}

/// Replace calls to tiny actions with their inlined return expressions.
/// Returns the transformed program when at least one call was inlined
/// (the caller re-analyzes it from scratch), or None when nothing
/// changed. Eligibility is fixed from the program as analyzed, but the
/// caller re-analyzes the result, so inlining cascades: an action whose
/// body becomes a single call-free return only because an inner call
/// was inlined becomes eligible in the next pass, and is inlined then.
/// Each step is checked afresh against the current program, so the
/// cascade stays within the eligibility rules.
pub fn inline_small_actions(analyzed: &AnalyzedProgram) -> Option<Program> {
    let candidates = collect_candidates(&analyzed.program);
    if candidates.is_empty() {
        return None;
    }
    let mut program = analyzed.program.clone();
    let mut inliner = Inliner {
        candidates: &candidates,
        call_targets: &analyzed.call_targets,
        changed: false,
    };
    for stmt in program.statements.iter_mut() {
        inliner.inline_stmt(stmt);
    }
    if inliner.changed {
        Some(program)
    } else {
        None
    }
}

/// Give every node of an inlined body expression the call site's line
/// and column (see the call replacement above). Only line/col move: the
/// byte offsets stay the definition's, so each node keeps a distinct
/// span for the span-keyed type/binding maps (two nested nodes stamped
/// with the identical span would overwrite each other's recorded type).
/// Parameter references are restamped too; they are substituted away
/// immediately afterwards.
fn restamp(expr: &mut Expr, span: Span) {
    fn at(s: &mut Span, span: Span) {
        s.line = span.line;
        s.col = span.col;
    }
    match expr {
        Expr::Literal { span: s, .. } => *s = span,
        Expr::Variable { name } => name.span = span,
        Expr::Unary { expr, span: s, .. } => {
            at(s, span);
            restamp(expr, span);
        }
        Expr::Binary {
            left,
            right,
            span: s,
            ..
        } => {
            at(s, span);
            restamp(left, span);
            restamp(right, span);
        }
        Expr::Call {
            callee,
            args,
            span: s,
        } => {
            at(s, span);
            at(&mut callee.span, span);
            for arg in args {
                restamp(arg, span);
            }
        }
        Expr::StructLit {
            name,
            fields,
            span: s,
        } => {
            at(s, span);
            at(&mut name.span, span);
            for (field, value) in fields {
                at(&mut field.span, span);
                restamp(value, span);
            }
        }
        Expr::EnumLit {
            enum_name,
            variant,
            args,
            span: s,
            ..
        } => {
            at(s, span);
            at(&mut enum_name.span, span);
            at(&mut variant.span, span);
            for arg in args {
                restamp(arg, span);
            }
        }
        Expr::Field {
            base,
            field,
            span: s,
        } => {
            at(s, span);
            at(&mut field.span, span);
            restamp(base, span);
        }
        Expr::Array {
            elements,
            span: s,
        } => {
            at(s, span);
            for element in elements {
                restamp(element, span);
            }
        }
        Expr::Index {
            base,
            index,
            span: s,
        } => {
            at(s, span);
            restamp(base, span);
            restamp(index, span);
        }
    }
}
