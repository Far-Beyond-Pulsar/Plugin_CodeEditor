use plugin_editor_api::{EditorId, EditorMetadata, FileStructure, FileTypeDefinition, FileTypeId};

/// The curated base list plus one entry per extension of every language in
/// the [`pulsar_language`] registry, so an installed language's files show
/// up here without editing this file. Extensions already covered by the
/// static entries — and duplicates across languages (first registration
/// wins) — are skipped: the plugin manager maps extensions to a single
/// type id last-writer-wins, so two definitions sharing an extension would
/// silently shadow each other.
pub(super) fn file_types() -> Vec<FileTypeDefinition> {
    use serde_json::json;

    let mut types = vec![
        FileTypeDefinition {
            id: FileTypeId::new("rust_script"),
            extension: "rs".to_string(),
            display_name: "Rust".to_string(),
            icon: ui::IconName::Code,
            color: gpui::rgb(0xFF5722).into(),
            structure: FileStructure::Standalone,
            default_content: json!("// New Rust script\n"),
            creation_directory: None,
            cook: plugin_editor_api::file_types::copy_file_for_cook,

            categories: vec!["Scripts".to_string()],
        },
        FileTypeDefinition {
            id: FileTypeId::new("javascript"),
            extension: "js".to_string(),
            display_name: "JavaScript".to_string(),
            icon: ui::IconName::Code,
            color: gpui::rgb(0xF7DF1E).into(),
            structure: FileStructure::Standalone,
            default_content: json!("// New JavaScript file\n"),
            creation_directory: None,
            cook: plugin_editor_api::file_types::copy_file_for_cook,

            categories: vec!["Scripts".to_string()],
        },
        FileTypeDefinition {
            id: FileTypeId::new("typescript"),
            extension: "ts".to_string(),
            display_name: "TypeScript".to_string(),
            icon: ui::IconName::Code,
            color: gpui::rgb(0x3178C6).into(),
            structure: FileStructure::Standalone,
            default_content: json!("// New TypeScript file\n"),
            creation_directory: None,
            cook: plugin_editor_api::file_types::copy_file_for_cook,

            categories: vec!["Scripts".to_string()],
        },
        FileTypeDefinition {
            id: FileTypeId::new("python"),
            extension: "py".to_string(),
            display_name: "Python Script".to_string(),
            icon: ui::IconName::Code,
            color: gpui::rgb(0x3776AB).into(),
            structure: FileStructure::Standalone,
            default_content: json!("# New Python script\n"),
            creation_directory: None,
            cook: plugin_editor_api::file_types::copy_file_for_cook,

            categories: vec!["Scripts".to_string()],
        },
        FileTypeDefinition {
            id: FileTypeId::new("lua"),
            extension: "lua".to_string(),
            display_name: "Lua Script".to_string(),
            icon: ui::IconName::Code,
            color: gpui::rgb(0x2196F3).into(),
            structure: FileStructure::Standalone,
            default_content: json!("-- New Lua script\n"),
            creation_directory: None,
            cook: plugin_editor_api::file_types::copy_file_for_cook,

            categories: vec!["Scripts".to_string()],
        },
        FileTypeDefinition {
            id: FileTypeId::new("toml"),
            extension: "toml".to_string(),
            display_name: "TOML Configuration".to_string(),
            icon: ui::IconName::Page,
            color: gpui::rgb(0x9E9E9E).into(),
            structure: FileStructure::Standalone,
            default_content: json!("# TOML configuration file\n"),
            creation_directory: None,
            cook: plugin_editor_api::file_types::copy_file_for_cook,

            categories: vec!["Data".to_string()],
        },
        FileTypeDefinition {
            id: FileTypeId::new("markdown"),
            extension: "md".to_string(),
            display_name: "Markdown Document".to_string(),
            icon: ui::IconName::Page,
            color: gpui::rgb(0xFF5722).into(),
            structure: FileStructure::Standalone,
            default_content: json!("# New Document\n"),
            creation_directory: None,
            cook: plugin_editor_api::file_types::copy_file_for_cook,

            categories: vec!["Documents".to_string()],
        },
    ];

    let mut seen_extensions: std::collections::HashSet<String> =
        types.iter().map(|t| t.extension.clone()).collect();
    for language in pulsar_language::LanguageRegistry::current().all() {
        for extension in language.file_extensions {
            if !seen_extensions.insert((*extension).to_string()) {
                continue;
            }
            types.push(FileTypeDefinition {
                id: FileTypeId::new(format!("language_{extension}")),
                extension: (*extension).to_string(),
                display_name: language.display_name.to_string(),
                icon: ui::IconName::Code,
                color: gpui::rgb(0x9E9E9E).into(),
                structure: FileStructure::Standalone,
                // The language's comment syntax is not known here. Not empty:
                // that would take the type out of the New menu.
                default_content: json!("\n"),
                creation_directory: None,
                cook: plugin_editor_api::file_types::copy_file_for_cook,

                categories: vec!["Scripts".to_string()],
            });
        }
    }

    types
}

pub(super) fn editors() -> Vec<EditorMetadata> {
    vec![EditorMetadata {
        id: EditorId::new("script-editor"),
        display_name: "Script Editor".to_string(),
        supported_file_types: file_types()
            .into_iter()
            .map(|file_type| file_type.id)
            .collect(),
    }]
}

#[cfg(test)]
mod tests {
    #[test]
    fn registry_languages_start_without_a_comment_and_stay_creatable() {
        for file_type in super::file_types() {
            assert!(file_type.is_creatable(), "{}", file_type.extension);
            if file_type.id.as_str().starts_with("language_") {
                assert_eq!(file_type.default_content, serde_json::json!("\n"));
            }
        }
    }
}
