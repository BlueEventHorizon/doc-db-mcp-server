English | [日本語](ja/README.ja.md)

# doc-db MCP Server

[![License MIT](https://img.shields.io/badge/license-MIT-blue.svg)](LICENSE)
[![MCP](https://img.shields.io/badge/MCP-Compatible-green.svg)](https://modelcontextprotocol.io/)

doc-db is a general-purpose MCP server that searches Markdown with **embeddings, BM25, and full-text GREP** and optionally reranks the results. It uses Streamable HTTP and ships as a single Rust binary with SQLite bundled. See [VERSION](VERSION) and [CHANGELOG.md](CHANGELOG.md) for the canonical version and release history.

AI assistants such as Claude Code read project specifications, designs, and rules as they work. As the number of files grows, it gets harder to tell which ones to read. Loading them all can exceed the context limit, while searching only for exact keywords can miss relevant documents. doc-db searches pre-indexed Markdown for natural-language questions in English or Japanese, IDs, filenames, identifiers, and arbitrary terms.

Inference for embeddings and reranking can run through the **OpenAI API** or locally on an **Apple Silicon Mac** with Hugging Face's Text Embeddings Inference (TEI) and the Japanese `ruri-v3` models. Local inference needs no API key and keeps documents and questions on your Mac while it runs. The first model download connects to Hugging Face. The default `auto` setting chooses local inference if there is no API key.

Unchanged files share embeddings across branches, so only changed files incur recomputation costs. Syncing a complete file list also removes deleted files from the series being synced.

![Two-layer search: The AI sends a question, doc-db returns a broad set of candidates, and the AI reads the text to decide which documents it needs.](docs/images/two-layer.en.svg)

## Installation

### Homebrew (recommended)

```bash
brew tap blueeventhorizon/doc-db https://github.com/BlueEventHorizon/doc-db-mcp-server
brew install blueeventhorizon/doc-db/doc-db
if [ -n "${ZSH_VERSION:-}" ]; then rehash; fi
doc-db --version
```

In zsh, `rehash` refreshes the command cache after installation. If zsh suggests changing `doc-db` to `.doc-db`, press `n` to keep the command. `.doc-db` is a directory.

Homebrew uses a prebuilt package (a **bottle**) for both installs and upgrades when the formula lists a compatible one. The targets are Apple Silicon Macs running macOS 15 (Sequoia) or 26 (Tahoe). Without a matching bottle, Homebrew builds doc-db from source using Rust and CMake. You don't need to run `cargo install` yourself.

#### First launch with local inference (Apple Silicon Mac)

After installing doc-db, paste the following commands together. They install TEI and Python, download and verify the models, and start doc-db only if those steps succeed. You don't need to edit the configuration file or start TEI yourself. See [Prepare local inference](#prepare-local-inference) for the tested setup and memory notes.

```bash
brew install text-embeddings-inference python &&
doc-db provider set local &&
"$(brew --prefix)/bin/python3" "$(brew --prefix doc-db)/share/doc-db/provision_models.py" download &&
doc-db
```

The first run downloads the models from Hugging Face, shows progress, and stores them in `~/.doc-db/models/` by default. doc-db starts both the embedding and reranking processes. When it prints `doc-db ... 起動 (127.0.0.1:58080)` (started), you can [register your MCP client](#4-register-your-mcp-client). On subsequent runs, just start `doc-db`. If you already run it as a LaunchAgent, follow the [restart instructions](#restart-after-an-upgrade) instead of running `doc-db` yourself.

**Using OpenAI?** Skip the TEI installation and model download. Run `doc-db provider set openai`, [set your API key as an environment variable](#2-choose-an-inference-provider), and start `doc-db`.

To check the installed version, sample configuration, and MCP initialization against a temporary database, run `brew test blueeventhorizon/doc-db/doc-db`.

#### Upgrade with Homebrew

```bash
brew update                                    # Refresh the tap and formula
brew upgrade blueeventhorizon/doc-db/doc-db    # Install the new version
doc-db --version                               # Check the installed version
```

`brew upgrade` replaces the binary on disk. **A running doc-db process keeps using the old version until you restart it.** If you started it by hand, stop the process and start `doc-db` again. If it runs as a LaunchAgent, see [Restart after an upgrade](#restart-after-an-upgrade).

The upgrade leaves `~/.doc-db/` (configuration, SQLite database, and logs) untouched. The formula installs the binary, sample configuration, and model provisioning script. Check [CHANGELOG.md](CHANGELOG.md) before upgrading for new configuration fields or changes that require rebuilding the database.

### Build from source

You need the stable Rust toolchain, a C compiler, and CMake.

```bash
git clone https://github.com/BlueEventHorizon/doc-db-mcp-server.git
cd doc-db-mcp-server
make build            # Build with dependencies locked in Cargo.lock
./doc-db --version    # Print the value from VERSION
```

## Setup

### 1. Configure doc-db

The Rust server uses **`~/.doc-db/doc-db.yaml`**. If the file is missing, the first startup or `doc-db provider set` creates it from the bundled example. Existing configuration is not overwritten, and invalid configuration causes an error. `doc-db --show-config` shows the defaults if the file is missing and does not create it.

If you're using an older release or want to edit the configuration before first startup, copy the example yourself:

```bash
mkdir -p ~/.doc-db
cp -n "$(brew --prefix doc-db)/share/doc-db/doc-db.yaml.example" ~/.doc-db/doc-db.yaml
# If you built from source, use doc-db.yaml.example from this repository.
```

Here's an excerpt. For all fields and defaults, see [doc-db.yaml.example](doc-db.yaml.example).

```yaml
server:
  port: 58080
  db_path: "~/.doc-db/docdb.sqlite" # `~/` expands to $HOME (v0.1.10+)
provider:
  select: auto # openai | local | auto
local:
  base_url: "http://127.0.0.1:8080"
  # manage_tei: false # Connect to your own TEI. If omitted with the default endpoints, doc-db starts TEI itself.
  # If db_path is omitted, doc-db inserts .local before the extension of server.db_path.
embedding:
  model: "text-embedding-3-large" # Changing this requires rebuilding the DB.
  dim: 3072 # -3-large=3072 / -3-small=1536
  timeout_seconds: 60
rerank:
  model: "gpt-4o-mini"
  factor: 3
  timeout_seconds: 30
chunker:
  max_chunk_size: 1500
bm25:
  k1: 1.5
  b: 0.75
fetcher:
  enabled: false # Enable document ingestion via url; disabled if omitted.
  timeout_seconds: 30
  allow_private: false
trash:
  retention_days: 3 # Days to retain trashed indexes before automatic purging.
  interval_seconds: 3600 # How often the purge worker checks for expired entries.
log:
  path: "~/.doc-db/doc-db.log" # Optional; defaults to this path. Also accepts "stdout" or "stderr".
  level: "info" # debug/info/warn/error
```

Edit the generated file to change these settings. Unknown keys, invalid values, or missing required fields prevent startup.

### 2. Choose an inference provider

Use `provider.select` to choose a provider. You can check the configured value with `doc-db provider get` and change it with `doc-db provider set local` (or `openai` / `auto`) without editing YAML. See `doc-db provider --help`. `set` only changes the configuration; restart doc-db to apply it and check the startup log to see which provider was selected.

| Provider         | Startup behavior                                                                                                                                                                 |
| ---------------- | -------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| `openai`         | Requires a successful OpenAI probe at startup. Set `OPENAI_API_DOCDB_KEY`, or `OPENAI_API_KEY` if the former is unset. Do not put the key in YAML.                               |
| `local`          | No API key is needed. After one-time setup, doc-db starts TEI for embeddings and reranking.                                                                                      |
| `auto` (default) | Without an API key, selects `local`. With a key, probes OpenAI and tries to start with `local` if the probe fails. The decision is made once at startup and recorded in the log. |

`openai` and `local` use separate databases. Your existing OpenAI index stays at `server.db_path`. When switching to local inference, sync each KEY and series again into the local database. OpenAI vectors cannot be reused in the local database.

#### Prepare local inference

The tested setup is **macOS on Apple Silicon (Metal) with Text Embeddings Inference (TEI) 1.10.0**. The stated memory requirement is **32 GB**, but testing was done **only on a 64 GB Mac**; machines with less memory are unverified. On the 64 GB machine, the embedding process temporarily allocated 53–56 GB during startup.

Install the [TEI](https://github.com/huggingface/text-embeddings-inference/tree/v1.10.0) `text-embeddings-router` with `brew install text-embeddings-inference`, then use Python 3 to download pinned model revisions from Hugging Face:

```bash
python3 "$(brew --prefix doc-db)/share/doc-db/provision_models.py" download
# If you built from source: python3 scripts/local/provision_models.py download
```

The script reports bytes received per file and the percentage when the total size is known. It verifies hashes after each download.

Models go to `~/.doc-db/models/` by default. To use another directory, give the same path to `download <保存先>` (`<保存先>` is the destination) and `local.models_dir`. If you already downloaded the models to `~/.cache/doc-db/models` using the previous instructions, point `local.models_dir` there instead of downloading them again.

```bash
doc-db provider set local
```

`doc-db` starts two TEI processes from `PATH` on available loopback ports and waits for both to respond before listening for MCP connections. It does not download models at startup. When doc-db stops, it also stops the TEI processes it started.

To use separately managed TEI, set `local.manage_tei: false` and provide the endpoints. If you have existing custom endpoints and omit `manage_tei`, doc-db continues to connect to the externally managed TEI.

### 3. Start doc-db

Once your provider is ready, start `doc-db`. `doc-db --show-config` prints the resolved settings without making network calls or reporting which provider would actually be selected.

**The server opens and writes to `log.path` itself** (v0.1.12+), so you no longer need to redirect output with `doc-db > /tmp/doc-db.log 2>&1 &`.

```bash
doc-db &                  # Writes logs to ~/.doc-db/doc-db.log by default
make show-log             # Follow the log with tail -f
make show-config          # Show the resolved configuration, log, and database paths
doc-db --show-config      # Same as above, without make
```

The Rust server listens on `127.0.0.1`. Connect from a trusted client on the same machine at `http://localhost:58080/mcp`. Requests with a browser Origin header are rejected. `local_path` can refer to regular files readable by the server process.

If you're keeping an existing SQLite database, stop the Go server and back up the database before starting the Rust server.

#### Start automatically on macOS (optional)

To start doc-db at login, set up a LaunchAgent. The [macOS autostart guide](docs/doc-db-mac-autostart.md) covers provider selection, supplying the API key, checking startup, changing settings, and stopping the server.

The guide uses `com.local.doc-db` as an example plist label. If you run `launchctl` directly, use the label and plist path you actually registered.

##### Restart after an upgrade

After `brew upgrade`, restart doc-db to run the new version.

- **If you cloned this repository**, run these commands from the working directory. They use `scripts/doc_db_server.sh`:

  ```bash
  make server-status     # Show the running process, listening port, and installed version; warn if the running version is older
  make server-restart    # Restart the server
  make server-stop       # Unregister and stop it (kill alone lets KeepAlive restart it)
  make server-start      # Register and start it
  ```

  The script detects the LaunchAgent if it finds exactly one matching plist. If it cannot identify yours, set `DOCDB_LAUNCH_LABEL`. If the plist is not at `~/Library/LaunchAgents/<label>.plist`, also set `DOCDB_LAUNCH_PLIST`.

  ```bash
  DOCDB_LAUNCH_LABEL=com.blueeventhorizon.doc-db make server-restart
  ```

  If the label doesn't match, you may see `エラー: plist がありません: ~/Library/LaunchAgents/com.local.doc-db.plist` (plist not found). Check the registered label with `launchctl list | grep -i doc-db`.

- **If you installed only through Homebrew**, the repository's Makefile and `scripts/` are not included. Re-register the agent with `launchctl bootout` followed by `launchctl bootstrap`, as shown under `4. 設定を変更した場合` (After changing settings) in the [macOS autostart guide](docs/doc-db-mac-autostart.md).

### 4. Register your MCP client

Register the server by **URL** for Streamable HTTP. Do not use a subprocess `command`.

**Claude Code (user scope):**

```bash
claude mcp add --transport http -s user doc-db http://localhost:58080/mcp
```

**Claude Desktop** (`~/Library/Application Support/Claude/claude_desktop_config.json`):

```json
{
  "mcpServers": {
    "doc-db": {
      "url": "http://localhost:58080/mcp"
    }
  }
}
```

## How search works

doc-db uses a two-layer architecture (PHIL-01):

1. **The server prioritizes recall.** It runs embedding search, BM25, and full-text GREP in parallel and returns a broad candidate pool (over-recall) to avoid missing relevant documents.
2. **The AI agent makes the final decision.** It inspects each returned chunk's `origin_signals`, `heading_path`, and text to decide which documents warrant reading in full.

Reranking is an optional way to improve ranking. It doesn't increase recall (PHIL-02). See the [AI integration guide](docs/AI_INTEGRATION_GUIDE.md) for details.

![Search by meaning, terms, and literal text in parallel. The merged results indicate which methods found each hit.](docs/images/search-signals.en.svg)

| Method                           | How it works                                                                   | Good for                                                           | Weak at                       | Input                                                         |
| -------------------------------- | ------------------------------------------------------------------------------ | ------------------------------------------------------------------ | ----------------------------- | ------------------------------------------------------------- |
| Embedding (`emb`)                | Finds nearby vectors representing the meaning of the question and each chunk.  | Paraphrases, natural language, matches across English and Japanese | IDs, filenames, rare terms    | The full question                                             |
| BM25 (`lex`)                     | Scores chunks by term frequency, weighting rare terms more than common ones.   | Terms and nouns                                                    | Paraphrases                   | Terms the server extracts from the question                   |
| Full-text GREP (`grep`)          | Checks for substring matches in the text, headings, and document paths.        | IDs, filenames, identifiers                                        | Semantic similarity           | Automatically detected tokens, quoted phrases, and `literals` |
| Rerank (`mode=rerank`, optional) | Reorders candidates by relevance using an OpenAI LLM or a local cross-encoder. | Ranking accuracy                                                   | Finding additional candidates | The first `top_n × rerank.factor` candidates                  |

### Indexing: split Markdown into chunks

doc-db splits Markdown at heading boundaries and divides long sections into evenly sized pieces. Each chunk has a heading path that follows its parent headings, for example `設計 > 検索 > BM25` (Design > Search > BM25), so you can identify the section in the result.

### Embeddings: search by meaning

The model converts each chunk's heading path and text into a vector and stores it. At query time, doc-db embeds the question the same way and looks for nearby vectors. For example, “how do I register it?” can match “steps to add it” even when the words differ. doc-db [reuses embeddings](#hash-based-deduplication-dif-02) for unchanged documents.

### BM25: search by terms

BM25 ranks chunks by how often the question's terms occur in their headings and text. Terms that occur in many chunks get less weight. IDs such as `FNC-001` count as single terms and boost chunks in which they appear. Contiguous alphanumeric strings are kept together, and character width and case are normalized before matching.

Japanese text doesn't use spaces between words. Instead of a dictionary, the tokenizer uses runs of the same character type: at least two consecutive kanji or three consecutive katakana. It also counts overlapping two-character tokens in longer runs. Hiragana, including particles, does not become a term.

```text
Question: 「名刺の登録方法について教えて」 (How do I register a business card?)
  Use the kanji runs (名刺, 登録方法) as terms.
  Also split the longer run into overlapping pairs (登録, 録方, 方法).
  Don't tokenize the hiragana (の, について, て).
  → Terms: 名刺, 登録方法, 登録, 録方, 方法
```

For literal phrases containing hiragana, such as `書き写しの誤り` (transcription error), use GREP by enclosing the phrase in `「」` or backticks.

### Full-text GREP: search by literal text

In the default `mode: all` and in `mode: rerank`, doc-db automatically extracts only tokens **shaped like identifiers**. It uses character patterns, including Rust regular expressions, not AI or a dictionary. It does not infer domain terms or add synonyms.

| Pattern                            | Examples                            |
| ---------------------------------- | ----------------------------------- |
| IDs and hyphenated words           | `FNC-001`, `doc-db`                 |
| Filenames or paths with extensions | `design_token.md`, `rust/search.rs` |
| snake_case                         | `max_chunk_size`                    |
| CamelCase                          | `StreamManager`                     |
| Mixed letters and digits           | `BM25`, `SHA256`, `v0.5.0`          |

In `LaunchAgent の再起動手順を教えて` (How do I restart a LaunchAgent?), the casing makes `LaunchAgent` detectable, but `再起動手順` (restart procedure) is not automatically searched as a literal. To search for that exact phrase, use `LaunchAgent の「再起動手順」を教えて` or pass the phrase in `literals`. This also works for proper nouns (such as Japanese names) that have no detectable identifier pattern.

If an automatically extracted token matches more than `max(top_n × 3, 30)` chunks, GREP drops it and leaves it to BM25. This limit does not apply to quoted phrases or explicit `literals`.

GREP looks for **normalized substring matches** in headings, text, and document paths. For example, it can find `design_token.md` by filename even when that string isn't in the document text. In explicit `mode: grep`, it searches for the entire query string without automatically extracting tokens.

### Combine the results and optionally rerank

For `all` and `rerank`, embeddings and BM25 each contribute their top `top_n` chunks and the best chunk from each of their top `min(top_n, 7)` documents. This keeps a document with many chunks from crowding out other relevant documents. GREP contributes chunks matching automatically detected tokens, quoted phrases, or explicit `literals`.

The server deduplicates the chunks, records every matching signal in `origin_signals`, and places chunks found by multiple signals first. It does not truncate the merged pool, which can return **more than `top_n` hits**.

With `mode=rerank`, the model scores the leading candidates against the question and reorders them without adding new ones. OpenAI uses an LLM; local inference uses a cross-encoder that scores each question–candidate pair. If OpenAI reranking fails and `local.rerank_base_url` is configured, doc-db retries locally. If reranking fails, the server returns the merged order and reports the failure in `warnings`.

If query embedding fails, the default is to return `EMBEDDING_FAILED` so callers don't miss a provider failure. With `lexical_fallback: true`, `all` and `rerank` instead return the BM25 and GREP results and report the failure in `warnings`.

For tokenization evaluation, threshold rationale, and output fields, see [DES-001 §6: Search pipeline](docs/specs/base/design/DES-001_doc_db_mcp_server_design.md). For an overview of lexical, dense, hybrid, and reranking methods, see [Search techniques for finding requirements and design documents][search-techniques].

## Architecture

From the MCP client's perspective:

```mermaid
flowchart TD
    Client["MCP client<br/>(Claude Code, Claude Desktop, etc.)"]
    Client -->|"Streamable HTTP (MCP 2025-03)<br/>http://localhost:58080/mcp"| Tools

    subgraph "MCP Server (rmcp) — 11 tools"
        Tools["upsert_documents / delete_documents / delete_series<br/>query / list_indexes / trash_index / list_trashed_indexes / restore_index<br/>sync_documents / get_sync_status / schedule_delete_series"]
        Chunker["Chunker<br/>(splits at heading boundaries)"]
        Embedder["Embedder<br/>(OpenAI / local TEI)"]
        SearchPipeline["Search Pipeline<br/>emb + lex + grep in parallel"]
        Reranker["Reranker<br/>(LLM / cross-encoder)"]
        Store["Store (SQLite)<br/>WAL / chunks / embeddings"]

        Tools --> Chunker
        Tools --> Embedder
        Tools --> SearchPipeline
        SearchPipeline --> Reranker
        Chunker --> Store
        Embedder --> Store
        SearchPipeline --> Store
    end

    Trash["Trash Worker<br/>(automatic purging)"] -.->|"Permanently deletes expired entries"| Store
```

The three-signal pipeline inside `query` (PHIL-01):

```mermaid
flowchart LR
    Query(["Query"]) --> Emb["Embedding search<br/>(vector similarity)"]
    Query --> Lex["BM25 search<br/>(term frequency)"]
    Query -->|"Identifier-like tokens + literals"| Grep["Full-text GREP<br/>(literal matching)"]

    Emb --> Merge["Merge candidate pools<br/>(attach origin_signals)"]
    Lex --> Merge
    Grep --> Merge

    Merge -->|"mode=rerank only"| Rerank["Rerank<br/>(optimize ranking)"]
    Merge -->|"mode=all (default)"| Result(["Search results"])
    Rerank --> Result
```

### Layers

Higher layers depend on lower layers only. There are no circular dependencies.

| Module                 | Responsibility                                                                 |
| ---------------------- | ------------------------------------------------------------------------------ |
| `rust/main.rs`         | CLI, MCP listener, periodic cleanup worker                                     |
| `rust/server.rs`       | MCP tools, per-KEY locking, sync jobs                                          |
| `rust/search.rs`       | Embedding search, BM25, full-text GREP, LLM reranking                          |
| `rust/chunker.rs`      | Markdown chunking at heading boundaries                                        |
| `rust/network.rs`      | OpenAI and local TEI requests, URL fetching, local file reads                  |
| `rust/tei.rs`          | Starts and stops local TEI child processes                                     |
| `rust/original.rs`     | Reads the original files for `local_path` documents at query time              |
| `rust/provider_cli.rs` | `doc-db provider get/set`                                                      |
| `rust/store.rs`        | SQLite with WAL; transactions for incremental indexing and scheduled deletions |
| `rust/config.rs`       | YAML configuration (`~/.doc-db/doc-db.yaml`)                                   |

## MCP tools

| Tool                     | Purpose                                                                                                                                                                                                                    |
| ------------------------ | -------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| `upsert_documents`       | Index or update documents using exactly one of `content`, `url`, or `local_path`.                                                                                                                                          |
| `delete_documents`       | Delete documents with specified `file_id` values (also called `path`) from a series.                                                                                                                                       |
| `delete_series`          | Remove a series from every record under a KEY (v0.1.9+). Use this to clean up a branch.                                                                                                                                    |
| `query`                  | Search with embeddings, BM25, and GREP (automatically detected tokens and `literals`), with optional reranking.                                                                                                            |
| `list_indexes`           | List indexed KEYs and their chunk counts, excluding trashed indexes.                                                                                                                                                       |
| `trash_index`            | Move a KEY to the trash. Replaces `delete_index`; automatically purges the index after the retention period rather than deleting it immediately.                                                                           |
| `list_trashed_indexes`   | List trashed KEYs and the time remaining before they are purged.                                                                                                                                                           |
| `restore_index`          | Make a trashed KEY available again before it is purged.                                                                                                                                                                    |
| `sync_documents`         | Desired-state sync (v0.2.0+). Treats `documents` as the complete current set and detaches omitted paths from the series without waiting for the retention period. Returns a `job_id` immediately for the asynchronous job. |
| `get_sync_status`        | Poll sync progress, completion, and errors by `job_id` (v0.2.0+).                                                                                                                                                          |
| `schedule_delete_series` | Schedule deletion of a whole series (v0.2.0+). A startup sweep or periodic purge removes it later; syncing again cancels the pending deletion.                                                                             |

Trashed indexes are restorable during the retention period, which defaults to three days.

### `query` modes

| Mode     | Behavior                                                                                                                      |
| -------- | ----------------------------------------------------------------------------------------------------------------------------- |
| `all`    | **Default (v0.1.5+).** Runs all three signals in parallel and returns merged candidates with `origin_signals`.                |
| `rerank` | Collects candidates from all three signals, then reranks them using an OpenAI LLM or the local cross-encoder described above. |
| `emb`    | Embedding similarity only.                                                                                                    |
| `lex`    | BM25 only: scores occurrences of terms from the question in the text.                                                         |
| `grep`   | Full-text GREP only: searches the entire query as a substring after NFKC normalization and lowercasing.                       |
| `hybrid` | Legacy mode: combines embedding and BM25 rankings using RRF, without GREP.                                                    |

Each hit includes `origin_signals` with the applicable values from `["emb","lex","grep"]` so the calling agent can see which signals found it (QRY-OUT-03). See [How search works](#how-search-works) for how `all` and `rerank` build and merge their candidate pools.

### `upsert_documents` inputs

| Input        | When to use it                                                                                                                                  |
| ------------ | ----------------------------------------------------------------------------------------------------------------------------------------------- |
| `content`    | Send text directly. Useful for small or dynamically generated documents.                                                                        |
| `url`        | Fetch over HTTP(S) with SSRF protection. Available only with `fetcher.enabled: true`; disabled by default. Private IPs are rejected by default. |
| `local_path` | Read a file on the server by absolute path. Useful for large Markdown files without sending the text in the payload (v0.1.8+).                  |

`local_path` accepts only absolute paths to regular files, rejects `..` path components, validates the path again after resolving symlinks, and has a 10 MB limit.

**The database doesn't copy the body of a document indexed via `local_path`.** It stores vectors, heading paths, chunk hashes, and the original file location. Each search reads the original file to recover the text. Documents registered via `content` or `url` don't have an original file for the server to read, so the database stores their text.

Switching branches does not recompute embeddings for unchanged files. If the original is gone or changed since indexing, doc-db excludes chunks it cannot restore and reports `original unavailable, skipped: ...` in `warnings`. Syncing again (as doc-link does) fixes this. Documents indexed by older versions remain searchable. To switch old records to storing file locations, run `delete_series` and then sync again.

### Manage versions with series

`key` is the index namespace. A `series` identifies a version within that KEY:

```text
key: "myrepo"
  series: "main"      → snapshot of the main branch
  series: "feature-x" → snapshot of the feature branch
```

#### Hash-based deduplication (DIF-02)

![Syncing main creates embeddings. Syncing feature reuses embeddings for identical content and computes them only for changed documents.](docs/images/series-dedup.en.svg)

For the same `key + path`, **identical content (matching SHA-256 hashes) never triggers recomputation**. doc-db appends the new series name to the existing record's `series_keys` and skips the embedding call.

| Scenario                                                       | What happens                                                                      |
| -------------------------------------------------------------- | --------------------------------------------------------------------------------- |
| Switch branches and upsert identical content                   | Append the new branch to `series_keys` and count the upsert as skipped.           |
| Switch branches and upsert changed content (different SHA-256) | Create a new record and remove that series from the old record (DIF-03).          |
| Delete a branch (`delete_series`)                              | Remove it from `series_keys`. Permanently delete the record if no series remains. |
| A record is still referenced by other branches                 | Keep it.                                                                          |

For example, with 600 files across 10 branches and only a few differences, embedding calls and API charges apply only to changed files, not to every file on every branch.

##### Test coverage

Rust MCP integration tests verify that embeddings saved in the Go format can be reused by another series with no embedding API calls. Run `make test-go` for the Go reference tests:

- `internal/store/store_test.go::TestAppendAndCleanSeries_DIF02` checks that an existing hash only adds a series and that the old record is permanently deleted when it has no series left.
- `internal/mcp/mcp_test.go::TestUpsert_DIF02_SameHashSkips` checks that upserting identical content to a different series yields `Skipped=1` and both branches in `series_keys`.
- `internal/mcp/upsert_integration_test.go::TestUpsertIntegration_DIF02_DoesNotCallEmbedder` uses an embedder spy to verify that the matching-hash path does not call the embedding API.

Use `delete_series` (v0.1.9+) or the `/delete-db-series <name>` skill for branch cleanup.

#### Desired-state sync (v0.2.0+)

`upsert_documents` adds or updates entries but can't detect files deleted by the client. Pass the **complete current file list** to `sync_documents`. Paths missing from the list are immediately detached from the series and stop appearing in searches scoped to that series.

Orphaned records are scheduled for deletion. After `trash.retention_days` (three days in the example configuration), a startup sweep or the periodic purge worker deletes them permanently. Until then, syncing identical content restores them without recomputing embeddings. If a branch is deleted, `schedule_delete_series` can schedule removal of the entire series without deleting it immediately. Syncing again cancels the pending deletion.

## Use doc-db from an AI agent

Clients manage their own document lists and use doc-db to sync and search them. The repository bundles [eight reference skills for Claude Code](.claude/skills/README.md) to show how to implement a client:

| Skill                      | Purpose                                                                                                 |
| -------------------------- | ------------------------------------------------------------------------------------------------------- |
| `/update-db-specs`         | Sync the current set of specification documents, including additions, updates, and deletions (v0.2.0+). |
| `/update-db-rules`         | Sync the current set of rule documents the same way.                                                    |
| `/query-db-specs`          | Search specification documents using all three signals.                                                 |
| `/query-db-rules`          | Search rule documents using all three signals.                                                          |
| `/delete-db-series <name>` | Remove a specified series, such as a Git branch.                                                        |
| `/manage-db-indexes`       | View KEY metadata, move indexes to the trash, list trashed indexes, and restore them interactively.     |
| `/build-doc-db`            | Add, remove, or list general-purpose documents under the KEY `generic-docs`.                            |
| `/query-doc-db`            | Search general-purpose documents under `generic-docs` using all three signals.                          |

- The skills use the **Python 3.9+ standard library only** and call MCP over Streamable HTTP directly. No Claude Code MCP registration or third-party packages are needed.
- They resolve project documents from `.doc_structure.yaml` at the project root, which defines the specs and rules directories. KEY and series are derived automatically from the project name and Git branch.
- `/build-doc-db` and `/query-doc-db` do not use `.doc_structure.yaml`. They use a shared cross-project collection with the KEY `generic-docs` and series `main`. The registered document list is persisted in `~/.doc-db/skill-manifests/<key>.<series>.<digest>.json`.
- Copy the eight skill directories with `rsync` to use them in another project as-is.

See the [bundled skills guide](.claude/skills/README.md) and [AI integration guide](docs/AI_INTEGRATION_GUIDE.md) for setup, the `.doc_structure.yaml` format, and guidance on writing your own client.

## Documentation

| Document                                                                                                        | What it covers                                                                                                                       |
| --------------------------------------------------------------------------------------------------------------- | ------------------------------------------------------------------------------------------------------------------------------------ |
| [AI integration guide](docs/AI_INTEGRATION_GUIDE.md)                                                            | The two-layer design (PHIL-01), query modes, how to interpret `origin_signals`, typical workflows, and FAQ for AI skills and agents. |
| [Bundled skills guide](.claude/skills/README.md)                                                                | How to distribute the reference skills and use the `.doc_structure.yaml` format.                                                     |
| [APP-001: Core functional requirements](docs/specs/base/requirements/APP-001_doc_db_mcp_server_requirements.md) | The server's functional requirements.                                                                                                |
| [DES-001: Core design](docs/specs/base/design/DES-001_doc_db_mcp_server_design.md)                              | Architecture, data model, three-signal search (§6), and YAML configuration.                                                          |
| [Search techniques for finding requirements and design documents][search-techniques]                            | An introduction to lexical, dense, hybrid, and reranking methods.                                                                    |
| [APP-002: Installation requirements](docs/specs/install/requirements/APP-002_install_requirements.md)           | Requirements for the project's Homebrew tap.                                                                                         |
| [DES-002: Installation design](docs/specs/install/design/DES-002_install_design.md)                             | The Homebrew formula, consistency checks, and caveats.                                                                               |
| [CHANGELOG.md](CHANGELOG.md)                                                                                    | Release history in Keep a Changelog format.                                                                                          |
| [VERSION](VERSION)                                                                                              | The canonical version string in plain text.                                                                                          |

[search-techniques]: docs/%E8%A6%81%E4%BB%B6%E5%AE%9A%E7%BE%A9%E6%9B%B8%E3%83%BB%E8%A8%AD%E8%A8%88%E6%9B%B8%E3%82%92%E8%A6%8B%E8%90%BD%E3%81%A8%E3%81%95%E3%81%AA%E3%81%84%E3%81%9F%E3%82%81%E3%81%AE%E6%A4%9C%E7%B4%A2%E6%8A%80%E8%A1%93.md

## Development

```bash
make build                 # Build the Rust binary
make test                  # Run Rust unit and MCP integration tests (requires Python 3)
make test-go               # Run the pre-port Go implementation's reference tests
make test-scripts          # Regression-test server management, the spec matrix, skill manifests, local inference setup, and evaluation
make eval                  # Measure document recall per question on this repository's docs; set EVAL_PROVIDER=local for local inference
make spec-matrix           # Write the requirements/design-to-test matrix to DES-001 §11.1; run dprint fmt afterward
make spec-matrix-check     # Check the matrix against requirement IDs in test comments
cargo audit --deny unsound --deny yanked
make verify-version        # Check consistency between VERSION, CHANGELOG, .version-config.yaml, and the formula tag
make verify-tag            # Verify main's first-parent history, VERSION and the formula at the tag, and the pinned SHA
make show-config           # Show the resolved configuration, including log and DB paths
make show-log              # Follow the configured log file with tail -f
```

RustSec reports an unmaintained dependency warning for `chrono`, a transitive dependency of the official `rmcp` SDK. The audit keeps the warning visible and fails CI on known vulnerabilities, unsound dependencies, or yanked releases. See the [RustSec advisory](https://rustsec.org/advisories/RUSTSEC-2026-0543).

## License

MIT
