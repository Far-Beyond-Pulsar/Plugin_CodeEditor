# Changelog

## 0.2.0 (not released yet)

The changes since 0.1.5. This version needs a current Pulsar-Native `main`.

### New

- Multi-user editing: people in a shared project session edit the same document together.
- Script file types come from the engine's language registry, so derived script types open in the code editor.
- The editor uses your editor font settings.
- The language server's status shows in the editor, including a workspace that did not load.
- The AI chat's buffer tools open a file when they need it.
- The interface text can be translated.
- A release library for macOS on Apple silicon, built from source.

### Fixed

- Open tabs follow renames, moves and deletes, whether a language server or the file explorer made them. A tab with
  unsaved edits stays open when its file is deleted.
- Pasting and New File pick a free name instead of replacing a file, and a folder can't be pasted into itself.
- Chat tools act on the chat's own file, find it under any spelling of its path, and open no file outside the project.
- Opening a file, listing the project and writing scratch files no longer block the interface.

### Changed

- The license is now MPL 2.0.
