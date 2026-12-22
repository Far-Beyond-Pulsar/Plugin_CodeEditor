//! The plugin's editor provider: its file types and editors, offered to
//! the editor while the plugin is enabled (`plugin_manager::PluginEditorProvider`,
//! registered by the root's `build`).

use gpui::AppContext;
use gpui::{App, Window};
use plugin_editor_api::*;
use plugin_manager::{BuiltinEditorProvider, EditorContext};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use ui::dock::PanelView;

/// Wraps the script_editor_plugin crate as a built-in editor provider.
pub struct ScriptEditorBuiltinProvider;

impl BuiltinEditorProvider for ScriptEditorBuiltinProvider {
    fn provider_id(&self) -> &str {
        "com.pulsar.script-editor"
    }

    fn file_types(&self) -> Vec<FileTypeDefinition> {
        crate::file_types::file_types()
    }

    fn editors(&self) -> Vec<EditorMetadata> {
        crate::file_types::editors()
    }

    fn can_handle(&self, editor_id: &EditorId) -> bool {
        editor_id.as_str() == "script-editor"
    }

    fn ai_tools(&self) -> Vec<AiToolDefinition> {
        crate::ScriptEditorPlugin::default().ai_tools()
    }

    fn capabilities_for_file(&self, file_path: &Path) -> Vec<String> {
        crate::ScriptEditorPlugin::default().capabilities_for_file(file_path)
    }

    fn execute_ai_tool(
        &self,
        file_path: &Path,
        tool_name: &str,
        tool_args: JsonValue,
    ) -> Result<JsonValue, PluginError> {
        crate::ScriptEditorPlugin::default().execute_ai_tool(file_path, tool_name, tool_args)
    }

    fn create_editor(
        &self,
        file_path: PathBuf,
        editor_context: &EditorContext,
        window: &mut Window,
        cx: &mut App,
    ) -> Result<Arc<dyn PanelView>, PluginError> {
        // The language servers come from the editor's context, exactly as they do
        // for a plugin library; there is no process-wide handle to fall back on.
        let services = editor_context.services.clone();
        let project_root = editor_context.project_root.clone();
        if services.language_servers.is_none() {
            tracing::warn!("No language servers in the editor context; Script Editor LSP is off");
        }
        let settings = editor_context.settings.clone().with_services(services);
        let panel = cx.new(|cx| crate::ScriptEditorPanel::new_with_settings(window, cx, settings));
        panel.update(cx, |editor, ecx| {
            if let Some(project_root) = project_root {
                editor.set_project_path(project_root, window, ecx);
            }
            editor.open_file_deferred(file_path.clone(), window, ecx);
        });

        Ok(Arc::new(panel))
    }
}

/// Registers the editor provider.
pub(crate) fn build(p: &mut pulsar_plugins::PluginBuilder) {
    p.add(plugin_manager::PluginEditorProvider {
        origin: p.origin(),
        id: "com.pulsar.script-editor",
        create: || Arc::new(ScriptEditorBuiltinProvider),
    });
}
