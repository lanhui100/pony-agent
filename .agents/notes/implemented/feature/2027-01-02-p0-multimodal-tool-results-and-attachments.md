# ADR 2027-01-02: P0 Multimodal Tool Results, Vision Capability Catalog & Attachment Import

Status: implemented
Date: 2027-01-02
Scope: `pony-protocol`, `pony-provider`, `pony-tools`, `pony-agent-core`, `pony-cli`, `src-tauri`, `src/`

## Context

Previously, workspace image tools (`view_image` / `ImageArtifact`) returned only JSON metadata or raw integer arrays, desktop drag-and-drop and clipboard image pasting were not wired in `WorkspaceComposer.vue`, and `ProviderCapabilityPreset::OpenAiReasoning` defaulted `supports_image_input` to `false`. At the same time, adding multimodal tool results required preventing text-only models (such as `deepseek-reasoner` and `deepseek-r1`) from receiving image payloads that cause upstream HTTP 400 errors.

## Decision

1. **ToolResult wire contract (`crates/pony-protocol/src/tool_types.rs`)**:
   - Add `#[serde(default, skip_serializing_if = "Vec::is_empty")] pub images: Vec<ToolResultImage>` to `ToolResult`.
   - `ToolResultImage` uses `camelCase` fields (`mimeType`, `dataUrl`, optional `path`) and preserves full backward/forward serde compatibility with legacy JSON records lacking `images`.
2. **Producer & byte limits (`crates/pony-tools/src/image_artifact.rs`, `dispatcher.rs`)**:
   - Raise default `ImageReadOptions::max_bytes` from `2 MiB` to `8 MiB`.
   - Extract bounded multimodal `ToolResultImage` payloads via `build_tool_result_image` in `dispatcher::finalize_execution` (capped at `8 MiB`, max `1` image per artifact result) when a tool returns an `ImageArtifact` with embedded bytes.
3. **Fail-closed provider wire format (`crates/pony-provider/src/provider/wire_format.rs`)**:
   - Never inject images into `assistant` messages.
   - Anthropic emits base64 `image` blocks inside `tool_result` content; OpenAI emits a companion `user` multimodal message (`input_image` on Responses API).
   - Default/non-vision helpers are fail-closed (`supports_image_input = false`). Explicit `*_with_vision(..., supports_image_input)` entrypoints are called by `ProviderManager` using the resolved model capability.
4. **Vision capability catalog precedence (`crates/pony-provider/src/config/capabilities.rs`)**:
   - Keep `OpenAiReasoning` (`gpt-5`, `gpt-5.4`, `gpt-5.5`, `o1`, `o3`) at `supports_image_input: true`.
   - Place `DeepseekReasoner` (`deepseek-reasoner`, `deepseek-r1`, `deepseek-v4-pro`) and `DeepseekChat` before `OpenAiReasoning` and remove the overly broad `"reason"` pattern so text-only reasoners remain `supports_image_input: false`.
   - Add `#[serde(default)] pub supports_pdf_input: bool` (`true` for `AnthropicThinking`, `false` by default).
5. **Desktop/Web attachments (`attachment_import.rs`, `useComposerAttachments.ts`, `WorkspaceComposer.vue`)**:
   - Desktop drag-and-drop uses Tauri v2 `onDragDropEvent()` and invokes `import_attachment_from_path` (marked `DESKTOP_ONLY_COMMANDS` in `web_rpc.rs`, returning `501 unsupported_in_web` on Web RPC).
   - Reject symlinks on both source and target via `symlink_metadata`, pre-sniff PNG/JPEG/WEBP/GIF magic bytes before copying, stream-copy with `.take(max_bytes + 1)` into a temp file, and atomically `rename`.
   - Clipboard paste consumes `image/*` items (fallback `files`) and calls `preventDefault()` only when images are consumed, preserving Windows CRLF plain-text paste normalization.

## Alternatives considered

- **Global switching to a vision model**: Rejected because switching the active main model invalidates prompt cache and alters reasoning behavior.
- **Embedding base64 integer arrays in JSON `output`**: Rejected due to extreme token bloat and JSON serialization overhead.
- **Exposing `import_attachment_from_path` over Web RPC**: Rejected because Web clients already upload bytes through `import_attachment`, and accepting arbitrary host paths over HTTP widens the attack surface.

## Consequences

- Multimodal tool results work end-to-end for vision-capable Anthropic and OpenAI models while failing closed for non-vision models.
- Existing serialized `ToolResult` and `ProviderModelCapabilities` records continue to deserialize cleanly without migration.
- Non-vision `deepseek-reasoner` / `deepseek-r1` models stay safely classified as text-only.

## Verification

- `cargo test -p pony-provider --lib config::capabilities::tests`
- `cargo test -p pony-tools --lib dispatcher:: image_artifact attachment_import`
- `cargo test -p pony-provider --lib provider::wire_format`
- `npx vitest run tests/file-attachments.spec.ts tests/workspace-composer-attach.spec.ts tests/acceptance/p0-composer-drag-paste.spec.ts`
