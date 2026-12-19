//! Single registration point for all built-in Nianlai modules and extensions.
//!
//! Adding a new official feature or extension follows the 4-step SOP from
//! `docs/architecture.md` §3.4:
//! 1. Create an independent crate under `crates/extensions/nianlai-ext-<name>/`
//!    depending only on `nianlai-ext-sdk` (plus pure domain crates).
//! 2. Define its `ExtensionManifest` (`id`, SemVer `version`, `api_version`,
//!    `kind`, `permissions`) and declare contributions inside `activate()`.
//! 3. Add exactly **one** registration line in [`register_builtin_extensions`]
//!    below — zero edits to `nianlai-ui`.
//! 4. Run the host contract tests (enable/disable/re-enable idempotency, cleanup
//!    on disable, hotkey conflict checks, and dependency boundary verification).

use nianlai_core::{CoreCommandCallback, CoreExtension, ExtensionManager};
use nianlai_ext_sdk::Result;

/// Registers all built-in modules into `manager`.
pub fn register_builtin_extensions(
    manager: &mut ExtensionManager,
    core_callback: CoreCommandCallback,
) -> Result<()> {
    manager.register(Box::new(CoreExtension::with_handler(core_callback)))?;
    Ok(())
}
