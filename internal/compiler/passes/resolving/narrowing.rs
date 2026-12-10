// Copyright © SixtyFPS GmbH <info@slint.dev>
// SPDX-License-Identifier: GPL-3.0-only OR LicenseRef-Slint-Royalty-free-2.0 OR LicenseRef-Slint-Software-3.0

//! Narrowing of a `T?` to a `T` after a `null` check.
//!
//! See `docs/astro/src/content/docs/guide/experimental/optional-types.mdx` for the rules.

use crate::element_type::PropertyLookupMode;
use crate::expression_tree::{Callable, Expression, TwoWayBinding};
use crate::langtype::Type;
use crate::lookup::{LookupCtx, LookupResult};
use crate::namedreference::NamedReference;
use crate::object_tree::Element;
use smol_str::SmolStr;
use std::cell::RefCell;
use std::rc::Weak;

/// A value that a `null` check can narrow.
#[derive(Clone, Debug)]
pub(crate) enum NarrowPath {
    /// A `let` local or the argument of a closure, by its internal name
    Local(SmolStr),
    /// A parameter of the function or callback
    Argument(usize),
    Property(NamedReference),
    /// The model data of a repeated element
    ModelData(Weak<RefCell<Element>>),
    Field(Box<NarrowPath>, SmolStr),
}

impl PartialEq for NarrowPath {
    fn eq(&self, other: &Self) -> bool {
        match (self, other) {
            (Self::Local(a), Self::Local(b)) => a == b,
            (Self::Argument(a), Self::Argument(b)) => a == b,
            (Self::Property(a), Self::Property(b)) => a == b,
            (Self::ModelData(a), Self::ModelData(b)) => a.ptr_eq(b),
            (Self::Field(a, a_name), Self::Field(b, b_name)) => a_name == b_name && a == b,
            _ => false,
        }
    }
}

impl NarrowPath {
    fn root(&self) -> &NarrowPath {
        match self {
            Self::Field(base, _) => base.root(),
            _ => self,
        }
    }

    /// Whether nothing can assign the value, so its narrowing lasts for its whole scope.
    fn is_immutable(&self) -> bool {
        matches!(self.root(), Self::Local(_) | Self::Argument(_))
    }

    /// Whether `self` is `prefix`, or a field of it at any depth.
    fn starts_with(&self, prefix: &NarrowPath) -> bool {
        self == prefix || matches!(self, Self::Field(base, _) if base.starts_with(prefix))
    }

    /// Whether an assignment to the value may store it in a model row,
    /// whose model may then read back a different value.
    fn is_model_data(&self) -> bool {
        match self.root() {
            Self::ModelData(_) => true,
            Self::Property(nr) => is_bound_to_model_data(nr, 0),
            _ => false,
        }
    }

    /// The path of `expr`, with each local in `locals` replaced by its path.
    fn of(expr: &Expression, locals: &[(SmolStr, NarrowPath)]) -> Option<Self> {
        Some(match expr {
            Expression::ReadLocalVariable { name, .. } => {
                match locals.iter().rev().find(|(local, _)| local == name) {
                    Some((_, path)) => path.clone(),
                    None => Self::Local(name.clone()),
                }
            }
            Expression::FunctionParameterReference { index, .. } => Self::Argument(*index),
            Expression::PropertyReference(nr) => Self::Property(nr.clone()),
            Expression::RepeaterModelReference { element } => Self::ModelData(element.clone()),
            Expression::StructFieldAccess { base, name } => {
                Self::Field(Box::new(Self::of(base, locals)?), name.clone())
            }
            Expression::Unwrap { base, checked: true } => return Self::of(base, locals),
            _ => return None,
        })
    }
}

fn is_bound_to_model_data(nr: &NamedReference, depth: usize) -> bool {
    let element = nr.element();
    let element = element.borrow();
    if element.two_way_binding_node(nr.name()).is_some() {
        return true;
    }
    let Some(binding) = element.binding_cell_including_synthetic(nr.name()) else {
        return false;
    };
    let Ok(binding) = binding.try_borrow() else {
        return true;
    };
    binding.two_way_bindings.iter().any(|twb| match twb {
        TwoWayBinding::ModelData { .. } => true,
        TwoWayBinding::Property { property, .. } => {
            depth > 16 || is_bound_to_model_data(property, depth + 1)
        }
    })
}

/// `x` for a narrowed read `x` of a `T?` as `T`, and `expr` otherwise.
pub(crate) fn without_narrowing(expr: Expression) -> Expression {
    match expr {
        Expression::Unwrap { base, checked: true } => *base,
        expr => expr,
    }
}

/// The paths that aren't `null` if `expr` isn't `null`.
fn non_null_paths(expr: &Expression, locals: &mut Vec<(SmolStr, NarrowPath)>) -> Vec<NarrowPath> {
    if let Some(path) = NarrowPath::of(expr, locals) {
        return vec![path];
    }
    match expr {
        Expression::Cast { from, to: Type::Optional(_) } => non_null_paths(from, locals),
        // A `?.` chain, or a conversion from `T?` to `U?`: the value of `tmp`, and then `rest`.
        Expression::CodeBlock(statements) => match statements.as_slice() {
            [
                Expression::StoreLocalVariable { name, value },
                Expression::Condition { true_expr, false_expr, .. },
            ] if is_null(true_expr) => {
                let mut paths = non_null_paths(value, locals);
                if let Some(path) = NarrowPath::of(value, locals) {
                    locals.push((name.clone(), path));
                }
                paths.extend(non_null_paths(false_expr, locals));
                paths
            }
            _ => Vec::new(),
        },
        _ => Vec::new(),
    }
}

fn is_null(expr: &Expression) -> bool {
    match expr {
        Expression::NullLiteral => true,
        Expression::Cast { from, .. } => is_null(from),
        _ => false,
    }
}

/// For a comparison with `null`, the paths it proves aren't `null`,
/// and whether that's when the comparison is true (`!=`) rather than false (`==`).
pub(crate) fn null_check(expr: &Expression) -> Option<(Vec<NarrowPath>, bool)> {
    let Expression::BinaryExpression { lhs, rhs, op: op @ ('=' | '!'), .. } = expr else {
        return None;
    };
    let value = match (is_null(lhs), is_null(rhs)) {
        (false, true) => lhs,
        (true, false) => rhs,
        _ => return None,
    };
    Some((non_null_paths(value, &mut Vec::new()), *op == '!'))
}

/// The paths in both `a` and `b`.
pub(crate) fn intersection(mut a: Vec<NarrowPath>, b: &[NarrowPath]) -> Vec<NarrowPath> {
    a.retain(|path| b.contains(path));
    a
}

/// `a` with the paths of `b` that aren't in it yet.
pub(crate) fn union(mut a: Vec<NarrowPath>, b: Vec<NarrowPath>) -> Vec<NarrowPath> {
    for path in b {
        if !a.contains(&path) {
            a.push(path);
        }
    }
    a
}

/// Whether evaluating `expr` always ends in a `return`.
pub(crate) fn always_returns(expr: &Expression) -> bool {
    match expr {
        Expression::ReturnStatement(_) => true,
        Expression::CodeBlock(statements) => statements.iter().any(always_returns),
        Expression::Condition { true_expr, false_expr, .. } => {
            always_returns(true_expr) && always_returns(false_expr)
        }
        _ => false,
    }
}

/// Whether evaluating `expr` can assign a property or a model row.
/// A function counts as impure unless it's declared `pure`, since its body may not be resolved yet.
fn may_assign(expr: &Expression) -> bool {
    let mut r = false;
    expr.visit_recursive(&mut |e| match e {
        Expression::SelfAssignment { .. } => r = true,
        Expression::FunctionCall { function, .. } => {
            r |= match function {
                Callable::Builtin(f) => !f.is_pure(),
                Callable::Callback(nr) | Callable::Function(nr) => !nr
                    .element()
                    .borrow()
                    .lookup_property(nr.name(), PropertyLookupMode::InternalName)
                    .declared_pure
                    .unwrap_or(false),
            }
        }
        _ => {}
    });
    r
}

impl LookupCtx<'_> {
    /// `expr`, read as a `T` if it's a narrowed `T?`.
    pub(crate) fn narrow(&self, expr: Expression) -> Expression {
        if self.narrowed.is_empty() || !matches!(expr.ty(), Type::Optional(_)) {
            return expr;
        }
        match NarrowPath::of(&expr, &[]) {
            Some(path) if self.narrowed.contains(&path) => {
                Expression::Unwrap { base: Box::new(expr), checked: true }
            }
            _ => expr,
        }
    }

    pub(crate) fn narrow_lookup_result(&self, result: LookupResult) -> LookupResult {
        match result {
            LookupResult::Expression { expression, deprecated } => {
                LookupResult::Expression { expression: self.narrow(expression), deprecated }
            }
            result => result,
        }
    }

    /// End the narrowing of the paths that `expr` can change.
    pub(crate) fn invalidate_narrowing(&mut self, expr: &Expression) {
        if !self.pure_context
            && self.narrowed.iter().any(|path| !path.is_immutable())
            && may_assign(expr)
        {
            self.narrowed.retain(NarrowPath::is_immutable);
        }
    }

    /// Update the narrowing after the assignment `lhs = value` or `lhs op= value`.
    /// `assigns_value` is whether the assigned value can't be `null`.
    pub(crate) fn narrow_assignment(&mut self, lhs: &Expression, assigns_value: bool) {
        let Some(lhs) = NarrowPath::of(lhs, &[]) else {
            if !self.pure_context {
                self.narrowed.retain(NarrowPath::is_immutable);
            }
            return;
        };
        // The assignment copies the rest of the property's value.
        let mut kept = self
            .narrowed
            .iter()
            .filter(|path| path.root() == lhs.root() && !path.starts_with(&lhs))
            .cloned()
            .collect::<Vec<_>>();
        if assigns_value {
            kept.push(lhs);
        }
        kept.retain(|path| !path.is_model_data());
        if !self.pure_context {
            self.narrowed.retain(NarrowPath::is_immutable);
        }
        self.narrowed = union(std::mem::take(&mut self.narrowed), kept);
    }

    /// Start the body of a closure with the argument `arg_name`, and return the narrowing outside.
    /// The body runs any number of times, so it starts without the paths that it can change.
    pub(crate) fn begin_closure_narrowing(&mut self, arg_name: &SmolStr) -> Vec<NarrowPath> {
        let outer = self.narrowed.clone();
        self.declare_local_for_narrowing(arg_name);
        if !self.pure_context {
            self.narrowed.retain(NarrowPath::is_immutable);
        }
        outer
    }

    pub(crate) fn end_closure_narrowing(&mut self, outer: Vec<NarrowPath>, body: &Expression) {
        self.narrowed = outer;
        self.invalidate_narrowing(body);
    }

    /// End the narrowing of a local named `name`, since a new one hides it.
    pub(crate) fn declare_local_for_narrowing(&mut self, name: &SmolStr) {
        self.narrowed.retain(|path| !matches!(path.root(), NarrowPath::Local(n) if n == name));
    }
}
