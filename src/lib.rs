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
    #[cfg(feature = "enterprise")]
    pub use crate::ee;
    #[cfg(not(feature = "enterprise"))]
    use community as active;
    #[cfg(feature = "enterprise")]
    use ee::app as active;

    pub(crate) use active::{
        compose_context, initializers, mcp_tools, mount_routes, register_tasks, workers,
    };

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
        pub(crate) fn compose_context(_ctx: &AppContext) -> Result<()> {
            Ok(())
        }

        pub(crate) const fn workers(registry: WorkerRegistry) -> WorkerRegistry {
            registry
        }

        pub(crate) fn initializers(
            base: Vec<Box<dyn loco_rs::app::Initializer>>,
        ) -> Vec<Box<dyn loco_rs::app::Initializer>> {
            base
        }
        #[expect(
            clippy::missing_const_for_fn,
            reason = "the enterprise implementation of this seam is not const"
        )]
        pub(crate) fn mount_routes(_mounts: &mut RouteMounts, _ctx: &AppContext) {}
        #[expect(
            clippy::missing_const_for_fn,
            reason = "the enterprise implementation of this seam is not const"
        )]
        pub(crate) fn mcp_tools(tools: McpToolSet) -> McpToolSet {
            tools
        }
        #[expect(
            clippy::missing_const_for_fn,
            reason = "the enterprise implementation of this seam is not const"
        )]
        pub(crate) fn register_tasks(_tasks: &mut Tasks) {}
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
