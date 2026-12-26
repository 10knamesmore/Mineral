//! 业务代码通过 mineral_runtime 启动任务和线程。

use rustc_errors::DiagDecorator;
use rustc_hir::def::{DefKind, Res};
use rustc_hir::def_id::{DefId, LOCAL_CRATE};
use rustc_hir::{Expr, ExprKind};
use rustc_lint::{LateContext, LateLintPass, LintContext};
use rustc_middle::ty::TyCtxt;
use rustc_session::{declare_lint, impl_lint_pass};

declare_lint! {
    /// 禁止业务代码直接使用 Tokio 或标准库的任务、线程启动入口。
    pub(crate) MINERAL_BARE_SPAWN,
    Deny,
    "task or thread spawned outside mineral_runtime"
}

/// 按 Cargo 编译目标决定是否检查任务启动入口。
pub(crate) struct BareSpawn {
    /// `--all-targets` 下，库和二进制的业务代码由非测试编译检查。
    enabled: bool,
}

impl_lint_pass!(BareSpawn => [MINERAL_BARE_SPAWN]);

impl BareSpawn {
    /// 豁免运行时、测试辅助库、测试目标和不使用测试框架的示例与基准。
    pub(crate) fn new(tcx: TyCtxt<'_>) -> Self {
        let exempt = tcx.sess.opts.test
            || matches!(
                tcx.crate_name(LOCAL_CRATE).as_str(),
                "mineral_runtime" | "mineral_test"
            )
            || tcx.sess.io.input.opt_path().is_some_and(|path| {
                path.components().any(|part| {
                    matches!(
                        part.as_os_str().to_str(),
                        Some("tests" | "examples" | "benches")
                    )
                })
            });
        Self { enabled: !exempt }
    }
}

impl<'tcx> LateLintPass<'tcx> for BareSpawn {
    fn check_expr(&mut self, cx: &LateContext<'tcx>, expr: &'tcx Expr<'tcx>) {
        if !self.enabled {
            return;
        }

        // 在函数项取值处检查，覆盖重导出、别名和转为函数指针后再调用的情况。
        let (definition, span) = match expr.kind {
            ExprKind::Path(ref path) => match cx.qpath_res(path, expr.hir_id) {
                Res::Def(DefKind::Fn | DefKind::AssocFn, id) => (id, expr.span),
                _ => return,
            },
            ExprKind::MethodCall(method, ..) => {
                let Some(id) = cx.typeck_results().type_dependent_def_id(expr.hir_id) else {
                    return;
                };
                (id, method.ident.span)
            }
            _ => return,
        };
        if !is_spawn(cx.tcx, definition) {
            return;
        }

        cx.emit_span_lint(
            MINERAL_BARE_SPAWN,
            span,
            DiagDecorator(|diag| {
                let path = cx.tcx.def_path_str(definition);
                diag.primary_message(format!("direct use of `{path}` outside mineral_runtime"));
                diag.help("use `mineral_runtime::Spawner` to start tasks and threads");
            }),
        );
    }
}

/// 按定义所在的顶层模块和函数名匹配，避开进程启动及业务类型的同名方法。
fn is_spawn(tcx: TyCtxt<'_>, definition: DefId) -> bool {
    let name = tcx.item_name(definition);
    if !matches!(
        name.as_str(),
        "spawn"
            | "spawn_on"
            | "spawn_blocking"
            | "spawn_blocking_on"
            | "spawn_local"
            | "spawn_local_on"
            | "spawn_scoped"
            | "spawn_unchecked"
    ) {
        return false;
    }
    let path = tcx.def_path(definition);
    let Some(module) = path.data.first().and_then(|part| part.data.get_opt_name()) else {
        return false;
    };
    matches!(
        (tcx.crate_name(path.krate).as_str(), module.as_str()),
        ("tokio", "task" | "runtime") | ("std", "thread")
    )
}
