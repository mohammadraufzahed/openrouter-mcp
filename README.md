# openrouter-mcp

Open-source Rust MCP (Model Context Protocol) server for [OpenRouter](https://openrouter.ai), speaking JSON-RPC over stdio. Exposes the full multimodal surface of the OpenRouter REST API — chat, vision/audio/video analysis, image/audio/video generation, embeddings, reranking, structured decisions, model catalog search and cost lookup.

Rust port of [`@stabgan/openrouter-mcp-multimodal`](https://github.com/stabgan/openrouter-mcp-multimodal) with the same 19 tool names and semantics.

## Install

**Linux / macOS:**

```sh
curl -fsSL https://raw.githubusercontent.com/mohammadraufzahed/openrouter-mcp/main/install.sh | bash
```

**Windows (PowerShell):**

```powershell
irm https://raw.githubusercontent.com/mohammadraufzahed/openrouter-mcp/main/install.ps1 | iex
```

The installer detects your platform, downloads the matching binary from the latest GitHub Release, verifies its SHA-256 checksum, installs it, and prompts for your `OPENROUTER_API_KEY`.

## Requirements

- An [OpenRouter API key](https://openrouter.ai/keys)
- For manual builds only: Rust toolchain (`rustup`, stable)

## Manual install

**Any platform (needs Rust):**

```sh
cargo install --git https://github.com/mohammadraufzahed/openrouter-mcp
```

**Prebuilt binary** — grab yours from [Releases](https://github.com/mohammadraufzahed/openrouter-mcp/releases/latest):

| Platform | Asset |
|---|---|
| Linux x86_64 | `openrouter-mcp-linux-x86_64` |
| Linux aarch64 | `openrouter-mcp-linux-aarch64` |
| macOS Intel | `openrouter-mcp-macos-x86_64` |
| macOS Apple Silicon | `openrouter-mcp-macos-aarch64` |
| Windows x86_64 | `openrouter-mcp-windows-x86_64.exe` |

```sh
# Linux/macOS
curl -LO https://github.com/mohammadraufzahed/openrouter-mcp/releases/latest/download/openrouter-mcp-linux-x86_64
chmod +x openrouter-mcp-linux-x86_64
```

```powershell
# Windows
Invoke-WebRequest https://github.com/mohammadraufzahed/openrouter-mcp/releases/latest/download/openrouter-mcp-windows-x86_64.exe -OutFile openrouter-mcp.exe
```

Checksums for every asset are in `checksums.sha256` on the same release page.

## Configuration

| Variable | Default | Purpose |
|---|---|---|
| `OPENROUTER_API_KEY` | — | **Required.** OpenRouter API key. |
| `OPENROUTER_BASE_URL` | `https://openrouter.ai/api/v1` | API base override. |
| `OPENROUTER_DEFAULT_MODEL` | `openrouter/free` | Default model for tools that take `model`. |
| `OPENROUTER_OUTPUT_DIR` | current directory | Root for saved media. `save_path` args resolve under it. |
| `OPENROUTER_INPUT_DIR` | = `OPENROUTER_OUTPUT_DIR` | Allowed root for reading local input files. |
| `OPENROUTER_STATE_DIR` | `$XDG_STATE_HOME/openrouter-mcp` (or `~/.local/state/openrouter-mcp`) | Job state + model catalog cache directory. |
| `OPENROUTER_MAX_INLINE_IMAGE_BYTES` | `1048576` | Images ≤ this size are returned inline as MCP content blocks when no `save_path` is given. |
| `OPENROUTER_MAX_INLINE_AUDIO_BYTES` | `1048576` | Same for audio. |
| `OPENROUTER_MAX_INLINE_VIDEO_BYTES` | `0` | Videos are never inlined (always saved). |
| `OPENROUTER_MAX_IMAGE_BYTES` | `20971520` | Upload size cap for `analyze_image` inputs. |
| `OPENROUTER_MAX_AUDIO_BYTES` | `26214400` | Upload size cap for `analyze_audio` inputs. |
| `OPENROUTER_MAX_VIDEO_BYTES` | `104857600` | Upload size cap for `analyze_video` inputs. |
| `OPENROUTER_AUDIO_GEN_MAX_BYTES` | `52428800` | Cap on generated audio download size. |
| `OPENROUTER_VIDEO_GEN_MAX_BYTES` | `268435456` | Cap on generated video download size. |
| `OPENROUTER_MAX_RESULT_TEXT_CHARS` | `512000` | Truncation limit for large text results. |
| `OPENROUTER_MAX_TOKENS` | — | Global `max_tokens` applied when the caller doesn't set one. |
| `OPENROUTER_IMAGE_MAX_DIMENSION` | `1568` | Max image dimension before downscale for analysis. |
| `OPENROUTER_IMAGE_JPEG_QUALITY` | `80` | JPEG quality for re-encoded images. |
| `OPENROUTER_SESSION_BUDGET_USD` | `0` (unlimited) | Per-session spend cap; `health_check` reports remaining. |
| `OPENROUTER_MODEL_CACHE_TTL_MS` | `3600000` | Model catalog cache TTL. |
| `OPENROUTER_VIDEO_POLL_INTERVAL_MS` | `5000` | Poll interval for `generate_video` waiting mode. |
| `OPENROUTER_DEFAULT_VIDEO_GEN_MODEL` | `google/veo-3.1` | Default model for `generate_video`. |
| `OPENROUTER_ALLOW_UNSAFE_PATHS` | `false` | Allow `save_path`/input paths outside the output/input roots. |
| Provider routing (applied to every request): `OPENROUTER_PROVIDER_ORDER`, `OPENROUTER_PROVIDER_ONLY`, `OPENROUTER_PROVIDER_IGNORE`, `OPENROUTER_PROVIDER_QUANTIZATIONS`, `OPENROUTER_PROVIDER_SORT`, `OPENROUTER_PROVIDER_DATA_COLLECTION` (`allow` or `deny`), `OPENROUTER_PROVIDER_REQUIRE_PARAMETERS`, `OPENROUTER_PROVIDER_ALLOW_FALLBACKS`. |

## MCP client setup

Add to your MCP client config (Claude Desktop, Cursor, etc.):

```json
{
  "mcpServers": {
    "openrouter": {
      "command": "openrouter-mcp",
      "env": {
        "OPENROUTER_API_KEY": "sk-or-..."
      }
    }
  }
}
```

Or run the binary directly (adjust the path to wherever you installed it):

```json
{
  "mcpServers": {
    "openrouter": {
      "command": "/usr/local/bin/openrouter-mcp",
      "env": { "OPENROUTER_API_KEY": "sk-or-..." }
    }
  }
}
```

### Smoke test

```sh
printf '%s\n' \
  '{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2024-11-05","capabilities":{},"clientInfo":{"name":"t","version":"0"}}}' \
  '{"jsonrpc":"2.0","id":2,"method":"tools/list"}' \
  | OPENROUTER_API_KEY=sk-or-... openrouter-mcp
```

## Tools (19)

| Tool | Description |
|---|---|
| `chat_completion` | Send a conversation to any OpenRouter model; supports `response_format`, `tools`, `web_search`, `provider` routing, `models` fallback list. |
| `start_chat_completion` | Same as `chat_completion` but runs in a background job; returns `job_id`. |
| `get_chat_completion_status` | Poll a background chat job; `cancel=true` aborts it. |
| `analyze_image` | Vision Q&A over one or more images (path, URL, or data URL). |
| `generate_image` | Text-to-image via chat or dedicated `/images` endpoint; `input_images` for references; `save_path` to control output. |
| `analyze_audio` | Audio understanding Q&A with an audio-capable chat model. |
| `generate_audio` | Text-to-speech via `/audio/speech` or chat audio output; returns audio + transcript. |
| `speech_to_text` | Transcription via dedicated models (Whisper etc.); `verbose_json`, `diarize`, `keyterms`. |
| `analyze_video` | Video understanding Q&A. |
| `generate_video` | Submit a video generation job; `wait`/`max_wait_seconds` control blocking; poll `get_video_status`. |
| `get_video_status` | Check a video job; `download=false` inspects status only. |
| `embed_text` | Text → embedding vectors; one string or up to 256 inputs. |
| `rerank_documents` | Order documents by relevance to a query. |
| `decide` | Structured decisions: `noul` (yes/no), `choice`, `score`, `extract_*` over a `state`. |
| `search_models` | Search the model catalog by query/provider/modalities/free tier. |
| `get_model_info` | Full catalog record for one model id. |
| `validate_model` | Cheap existence check for a model id. |
| `get_generation` | Cost/usage lookup for a finished generation id. |
| `health_check` | API key validity, remaining credit, session spend, running jobs. |

## Media handling

- `analyze_image`, `analyze_audio`, `analyze_video` accept sandboxed file paths, `http(s)` URLs, or `data:` URLs.
- Generated media is saved under `OPENROUTER_OUTPUT_DIR` when it exceeds the inline threshold or when `save_path` is given; small image/audio results are also returned as inline MCP content blocks.
- `save_path` is always resolved relative to the output directory; writes outside it or to credential-looking files are refused.

## Development

```sh
cargo test          # unit tests
cargo clippy        # lint
cargo build --release
```

## License

MIT — see [LICENSE](LICENSE).
