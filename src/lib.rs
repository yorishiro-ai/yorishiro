//! The Yorishiro application: a Loco app with thin entry points, model-owned logic and background workers.
//! This file assembles the edition overlay; the single `Hooks` implementation lives in [`crate::app`].

pub mod app;
pub mod controllers;
pub mod data;
pub mod db;
pub mod dtos;

#[cfg(feature = "enterprise")]
#[path = "../ee/mod.rs"]
pub mod ee;

/// Assembly stays in the crate root; base modules remain independent of the overlay.
pub mod edition {
    use loco_rs::{Result, app::AppContext, task::Tasks};

    use crate::app::RouteMounts;
    use crate::controllers::mcp::McpToolSet;
    use crate::workers::registry::WorkerRegistry;

    #[cfg(feature = "enterprise")]
    pub use crate::ee;
    #[cfg(not(feature = "enterprise"))]
    use community as active;
    #[cfg(feature = "enterprise")]
    use ee::app as active;

    #[must_use]
    pub fn workers() -> WorkerRegistry {
        active::workers(WorkerRegistry::community())
    }

    pub(crate) fn mount_routes(mounts: &mut RouteMounts, ctx: &AppContext) {
        active::mount_routes(mounts, ctx);
    }

    pub(crate) fn mcp_tools(tools: McpToolSet) -> McpToolSet {
        active::mcp_tools(tools)
    }

    pub(crate) fn initializers(
        base: Vec<Box<dyn loco_rs::app::Initializer>>,
    ) -> Vec<Box<dyn loco_rs::app::Initializer>> {
        active::initializers(base)
    }

    pub(crate) fn compose_context(ctx: &AppContext) -> Result<()> {
        active::compose_context(ctx)
    }

    pub(crate) fn register_tasks(tasks: &mut Tasks) {
        active::register_tasks(tasks);
    }

    #[cfg(not(feature = "enterprise"))]
    mod community {
        use loco_rs::{Result, app::AppContext, task::Tasks};

        use crate::app::RouteMounts;
        use crate::controllers::mcp::McpToolSet;
        use crate::workers::registry::WorkerRegistry;

        #[expect(
            clippy::unnecessary_wraps,
            reason = "edition context composition shares a fallible contract"
        )]
        #[expect(
            clippy::missing_const_for_fn,
            reason = "the enterprise implementation of this seam is not const"
        )]
        pub(super) fn compose_context(_ctx: &AppContext) -> Result<()> {
            Ok(())
        }

        pub(super) const fn workers(registry: WorkerRegistry) -> WorkerRegistry {
            registry
        }

        pub(super) fn initializers(
            base: Vec<Box<dyn loco_rs::app::Initializer>>,
        ) -> Vec<Box<dyn loco_rs::app::Initializer>> {
            base
        }
        #[expect(
            clippy::missing_const_for_fn,
            reason = "the enterprise implementation of this seam is not const"
        )]
        pub(super) fn mount_routes(_mounts: &mut RouteMounts, _ctx: &AppContext) {}
        #[expect(
            clippy::missing_const_for_fn,
            reason = "the enterprise implementation of this seam is not const"
        )]
        pub(super) fn mcp_tools(tools: McpToolSet) -> McpToolSet {
            tools
        }
        #[expect(
            clippy::missing_const_for_fn,
            reason = "the enterprise implementation of this seam is not const"
        )]
        pub(super) fn register_tasks(_tasks: &mut Tasks) {}
    }
}
pub mod error;
pub mod initializers;
pub mod models;
pub mod services;
pub mod tasks;
pub mod workers;

pub use app::App;
pub use error::YorishiroError;
