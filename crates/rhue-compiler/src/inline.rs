//! Which functions get compiled right into their callers.
//!
//! A `local function` nothing ever reassigns is always that one function, so a
//! call to it can skip the call and just run the body. It has to be small and
//! simple: no calls, no `...`, no loops and no functions of its own. The VM still
//! shows it as its own frame in tracebacks, see `InlinedCall`.

use std::rc::Rc;

use rhue_parser::ast::*;

use crate::resolve::{Binding, Resolution};

/// About how many instructions a body can be. Past this the call itself hardly
/// matters and copies only make callers bigger.
const MAX_COST: u32 = 30;

/// A function calls can be swapped for.
#[derive(Clone)]
pub(crate) struct Inlinable {
    pub func: Rc<FunctionBody>,
    /// Every way out of it is a `return`.
    pub returns: bool,
    /// Every way out gives exactly one value.
    pub one_result: bool,
}

/// Checks whether calls to `func` can be inlined.
pub(crate) fn inlinable(func: &Rc<FunctionBody>, res: &Resolution) -> Option<Inlinable> {
    if func.is_vararg {
        return None;
    }
    let mut w = Walk {
        res,
        left: MAX_COST,
        one_result: true,
    };
    w.block(&func.body)?;
    let returns = always_returns(&func.body);
    Some(Inlinable {
        func: func.clone(),
        returns,
        one_result: returns && w.one_result,
    })
}

fn always_returns(block: &Block) -> bool {
    block.ret.is_some()
        || block.stmts.last().is_some_and(|s| match &s.kind {
            StmtKind::Do(b) => always_returns(b),
            StmtKind::If {
                branches,
                else_block: Some(e),
            } => branches.iter().all(|(_, b)| always_returns(b)) && always_returns(e),
            _ => false,
        })
}

struct Walk<'r> {
    res: &'r Resolution,
    left: u32,
    one_result: bool,
}

/// `None` as soon as something rules it out.
impl Walk<'_> {
    fn spend(&mut self) -> Option<()> {
        self.left = self.left.checked_sub(1)?;
        Some(())
    }

    fn block(&mut self, block: &Block) -> Option<()> {
        for s in &block.stmts {
            self.stmt(s)?;
        }
        if let Some(ret) = &block.ret {
            self.spend()?;
            self.one_result &= ret.values.len() == 1;
            self.exprs(&ret.values)?;
        }
        Some(())
    }

    fn stmt(&mut self, stmt: &Stmt) -> Option<()> {
        self.spend()?;
        match &stmt.kind {
            StmtKind::Local { values, .. } => self.exprs(values),
            StmtKind::Assign { targets, values } => {
                self.exprs(targets)?;
                self.exprs(values)
            }
            StmtKind::CompoundAssign { target, value, .. } => {
                self.expr(target)?;
                self.expr(value)
            }
            StmtKind::Do(b) => self.block(b),
            StmtKind::If {
                branches,
                else_block,
            } => {
                for (cond, body) in branches {
                    self.expr(cond)?;
                    self.block(body)?;
                }
                else_block.as_ref().map_or(Some(()), |b| self.block(b))
            }
            StmtKind::TypeAlias(_) => Some(()),
            StmtKind::While { .. }
            | StmtKind::Repeat { .. }
            | StmtKind::NumericFor { .. }
            | StmtKind::GenericFor { .. }
            | StmtKind::Break
            | StmtKind::Continue
            | StmtKind::Call(_)
            | StmtKind::Function { .. }
            | StmtKind::LocalFunction { .. } => None,
        }
    }

    fn exprs(&mut self, list: &[Expr]) -> Option<()> {
        list.iter().try_for_each(|e| self.expr(e))
    }

    fn expr(&mut self, expr: &Expr) -> Option<()> {
        // a local gets read where it is
        if let ExprKind::Name(name) = &expr.kind
            && let Binding::Local(_) = self.res.binding(name)
        {
            return Some(());
        }
        self.spend()?;
        match &expr.kind {
            ExprKind::Nil
            | ExprKind::Bool(_)
            | ExprKind::Number(_)
            | ExprKind::String(_)
            | ExprKind::Bytes(_)
            | ExprKind::Name(_) => Some(()),
            ExprKind::Interp(parts) => parts.iter().try_for_each(|p| match p {
                InterpPart::Text(_) => self.spend(),
                InterpPart::Expr(e) => self.expr(e),
            }),
            ExprKind::Group(e) | ExprKind::Cast { expr: e, .. } => self.expr(e),
            ExprKind::Unary { operand, .. } => self.expr(operand),
            ExprKind::Binary { lhs, rhs, .. } => {
                self.expr(lhs)?;
                self.expr(rhs)
            }
            ExprKind::IfElse {
                branches,
                else_expr,
            } => {
                for (cond, value) in branches {
                    self.expr(cond)?;
                    self.expr(value)?;
                }
                self.expr(else_expr)
            }
            ExprKind::Index { object, key } => {
                self.expr(object)?;
                self.expr(key)
            }
            ExprKind::Table(items) => items.iter().try_for_each(|i| match i {
                TableItem::Positional(v) => self.expr(v),
                TableItem::Keyed { key, value } => {
                    self.expr(key)?;
                    self.expr(value)
                }
            }),
            ExprKind::Call { .. }
            | ExprKind::MethodCall { .. }
            | ExprKind::Vararg
            | ExprKind::Function(_)
            | ExprKind::Error(_) => None,
        }
    }
}
