//! # Script Editor Plugin
//!
//! This plugin provides a professional code editor with LSP support for various programming languages.
//! It supports standalone script files in multiple languages including Rust, JavaScript, TypeScript, Python, Lua, TOML, and Markdown.
//!
//! ## File Types
//!
//! - **Rust Script** (.rs)
//! - **JavaScript** (.js)
//! - **TypeScript** (.ts)
//! - **Python Script** (.py)
//! - **Lua Script** (.lua)
//! - **TOML Configuration** (.toml)
//! - **Markdown Document** (.md)
//!
//! ## Editors
//!
//! - **Script Editor**: Code editor with file explorer, syntax highlighting, and LSP support

rust_i18n::i18n!("locales", fallback = "en");

use gpui::*;
use plugin_editor_api::*;
use std::sync::Arc;

// Script Editor modules
mod examples;
mod file_types;
mod script_editor;

// Re-export main types
pub use script_editor::{
    DiffFileEntry, FileExplorer, ScriptEditor as ScriptEditorPanel, ScriptEditorMode, TextEditor,
    TextEditorEvent,
};

/// The Script Editor Plugin
pub struct ScriptEditorPlugin;

impl Default for ScriptEditorPlugin {
    fn default() -> Self {
        Self
    }
}

impl EditorPlugin for ScriptEditorPlugin {
    fn metadata(&self) -> PluginMetadata {
        PluginMetadata {
            id: PluginId::new("com.pulsar.script-editor"),
            name: "Script Editor".to_string(),
            version: env!("CARGO_PKG_VERSION").into(),
            author: "Pulsar Team".into(),
            description:
                "Professional code editor with LSP support for multiple programming languages"
                    .to_string(),
        }
    }

    fn file_types(&self) -> Vec<FileTypeDefinition> {
        crate::file_types::file_types()
    }

    fn editors(&self) -> Vec<EditorMetadata> {
        crate::file_types::editors()
    }

    fn on_load(&mut self) {
        log::info!("Script Editor Plugin loaded");
    }
}

impl EditorPluginEditor for ScriptEditorPlugin {
    fn register_editors(&'static self, registry: &mut EditorFactoryRegistry) {
        registry.register_fn_with_settings(
            EditorId::new("script-editor"),
            |file_path, settings, window, cx| {
                let panel =
                    cx.new(|cx| ScriptEditorPanel::new_with_settings(window, cx, settings.clone()));

                panel.update(cx, |editor, ecx| {
                    editor.open_file_deferred(file_path.clone(), window, ecx);
                });

                let panel_arc: Arc<dyn ui::dock::PanelView> = Arc::new(panel.clone());
                log::info!("Created script editor instance for {:?}", file_path);
                Ok(panel_arc)
            },
        );
    }
}

impl EditorPluginStatusbar for ScriptEditorPlugin {}
impl EditorPluginAi for ScriptEditorPlugin {
    fn ai_tools(&self) -> Vec<AiToolDefinition> {
        script_editor::ai::tools::ai_tools()
    }

    fn execute_ai_tool(
        &self,
        file_path: &std::path::Path,
        tool_name: &str,
        tool_args: JsonValue,
    ) -> Result<JsonValue, PluginError> {
        script_editor::ai::tools::execute_ai_tool(file_path, tool_name, tool_args)
    }

    fn capabilities_for_file(&self, file_path: &std::path::Path) -> Vec<String> {
        script_editor::ai::tools::capabilities_for_file(file_path)
    }
}
impl EditorPluginComponents for ScriptEditorPlugin {
    fn component_definitions(&self) -> Vec<ComponentDefinition> {
        Vec::new()
    }
}
// Static built-ins are instantiated through the Rust API and must not emit the
// process-global dynamic loader symbols shared by every plugin.
#[cfg(not(feature = "builtin"))]
export_plugin!(ScriptEditorPlugin);

// This plugin's descriptor (`pulsar-plugin.toml`): linking the crate installs it.
pulsar_plugins::installed!("pulsar-plugin.toml", build);

/// Everything the plugin registers (the editor provider, with the `builtin`
/// feature).
#[cfg_attr(not(feature = "builtin"), allow(unused_variables))]
pub fn build(p: &mut pulsar_plugins::PluginBuilder) {
    // Text registered in English, translated where shown (`locales/`).
    pulsar_plugins::translations!(p);
    // The icon the editor shows beside this plugin (Extensions window).
    p.add(pulsar_plugins::PluginIcon {
        origin: p.origin(),
        format: pulsar_plugins::IconFormat::Png,
        bytes: include_bytes!("../icon.png"),
    });
    examples::build(p);
    #[cfg(feature = "builtin")]
    builtin_provider::build(p);
}

/// The plugin's editor provider, registered by `build` (origin-gated).
#[cfg(feature = "builtin")]
mod builtin_provider;

// The plugin as a library of its own, loaded by the editor from `plugins/editor`
// (`cargo build -p <this package> --release --features dll`).
#[cfg(feature = "dll")]
plugin_editor_api::export_plugin_build!();
