# EITA mail_sync

`EITA mail_sync` is a Rust CLI tool that synchronizes emails between a **source** and a **destination** IMAP server over TLS (port 993).

## Project overview

- **Language**: Rust (edition 2021)
- **Binary name**: `mail_sync`
- **Version**: 0.99.1
- **Repository**: https://github.com/pcs289/mail_sync
- **License**: Not specified in repository files

The tool reads a TOML configuration file containing credentials and optional include/exclude filters for the source server. It supports the following commands:

- `list`: Lists all mailboxes on the source or destination server.
- `check`: Verifies account credentials on the source or destination server.
- `sync`: Copies missing emails from the source to the destination, matching by `Message-ID` header to avoid duplicates.
- `backup --from-source|--from-dest --dir <PATH>`: Backs up emails from an IMAP server to a local Maildir folder.
- `restore --to-source|--to-dest --dir <PATH>`: Restores emails from a local Maildir folder to an IMAP server.
- `--dry-run`: Available on `sync`, `backup`, and `restore`; performs a validation run without actually copying emails.
- **Batch mode**: A single config file can contain multiple `[[accounts]]` to migrate several mailboxes in one run.

## Technology stack

| Category | Dependencies |
|----------|-------------|
| Error handling | `anyhow` |
| Logging | `tracing`, `tracing-log`, `tracing-subscriber`, `time` |
| Configuration parsing | `serde`, `toml`, `csv` |
| CLI | `clap` (derive feature), `clap-verbosity-flag` |
| IMAP / TLS | `imap`, `imap-proto`, `native-tls`, `utf7-imap` |
| Progress bars | `indicatif`, `console` |
| Hashing | `sha2` |
| Tables | `comfy-table` |
| Terminal colors | `owo-colors` |

## Code organization

Source code lives under `src/` and is split into six modules:

- **`main.rs`** — Entry point. Parses CLI arguments, initializes a `tracing_subscriber` with local timezone-aware timestamps, loads the TOML config, creates IMAP or Maildir stores, and dispatches the `List`, `Check`, `Sync`, `Backup`, or `Restore` command.
- **`cli.rs`** — CLI definition using `clap` derive macros. Defines the `Cli` struct (config path, subcommand, verbosity, threads) and the `Command` enum (`List`, `Check`, `Sync`, `Backup`, `Restore`).
- **`config.rs`** — Configuration parsing. Supports single-account (`[src]` + `[dst]`), multi-account inline (`[[accounts]]`), CSV-based account lists (`accounts_file`), and an optional `[settings]` block for global options. Also parses optional `[folder_map]` for mailbox name translation between source and destination.
- **`store.rs`** — Trait abstraction (`EmailStore`) that unifies IMAP and Maildir operations. Defines common types: `MailboxInfo`, `FetchedMsg`, `MailFlag`.
- **`session_manager.rs`** — IMAP store implementation (`ImapStore`) and the generic sync engine (`sync_stores`). `ImapStore` handles connection setup via `imap::ClientBuilder`, retry logic, and all IMAP operations. `sync_stores` works with any pair of `EmailStore` implementations.
- **`maildir.rs`** — Local Maildir store implementation (`MaildirStore`). Handles reading/writing emails in Maildir format, preserving flags in filenames (`:2,S`, `:2,FS`, etc.) and folder structure.

## Build and test commands

### Build

```shell
cargo build --release
```

The release profile is aggressively optimized for size:
- `strip = true`
- `opt-level = "z"`
- `lto = true`
- `codegen-units = 1`

The resulting binary is located at `target/release/mail_sync`.

### Development build

```shell
cargo build
```

### Run

```shell
# List source mailboxes
cargo run --release -- -c creds.conf list

# List destination mailboxes
cargo run --release -- -c creds.conf list --from-dest

# Check source credentials
cargo run --release -- -c creds.conf check --from-source

# Sync mailboxes
cargo run --release -- -c creds.conf sync

# Dry-run sync (validate without copying)
cargo run --release -- -c creds.conf sync --dry-run

# Backup source to local Maildir
cargo run --release -- -c creds.conf backup --from-source --dir ./backups

# Restore local Maildir to destination
cargo run --release -- -c creds.conf restore --to-dest --dir ./backups
```

### Tests

There are currently **no tests** in this project (no `tests/` directory, no `#[cfg(test)]` blocks, no test dependencies).

## Code style guidelines

- Use `tracing` for all logging output. The subscriber is configured in `main.rs` with a compact format, file/line numbers disabled, and local time offsets.
- Fatal errors in `session_manager.rs` currently use `std::process::exit(1)` after logging with `tracing::error!`.
- Return `anyhow::Result<()>` for fallible operations where possible.
- Prefer `expect` with descriptive messages for unrecoverable conditions inside the sync loop.

## Documentation guidelines

- **Do not use emojis, emoticons, or pictographic symbols in any project documentation** (README, AGENTS, inline comments, commit messages, etc.). Use plain text and standard punctuation only. This ensures consistent rendering across terminals, editors, and localization tools.

## Configuration file format

Create a TOML file (e.g., `creds.conf`).

### Single account (legacy format)

```toml
[src]
host = "mail.example.com"
user = "test@example.com"
password = "MyMailPassword"
include = "*"              # optional, comma-separated
exclude = "INBOX,Sent"     # optional, comma-separated
user_env = "SRC_USER"      # optional
password_env = "SRC_PASS"  # optional

[dst]
host = "mail2.example.com"
user = "test2@example.com"
password = "MyMail2Password"
user_env = "DST_USER"      # optional
password_env = "DST_PASS"  # optional
```

### Multiple accounts (batch format)

```toml
[[accounts]]
src = { host = "mail.example.com", user = "a@example.com", password = "Pass1" }
dst = { host = "mail2.example.com", user = "a@example.com", password = "Pass1", insecure = true }

[[accounts]]
src = { host = "mail.example.com", user = "b@example.com", password = "Pass2" }
dst = { host = "mail2.example.com", user = "b@example.com", password = "Pass2", insecure = true }
```

### Global settings

The optional `[settings]` block controls global behavior:

```toml
[settings]
accounts_file = "accounts.csv"  # optional, path to CSV file
threads = 5                     # optional, default number of parallel accounts
```

`accounts_file` can also be specified at the top level of the TOML for backward compatibility.

### Accounts from CSV

```toml
[settings]
accounts_file = "accounts.csv"

[src]
host = "mail.example.com"
include = "*"

[dst]
host = "mail2.example.com"
insecure = true
```

CSV formats supported:
- `user,password` — same credentials for both sides
- `src_user,src_password,dst_user,dst_password` — separate credentials per side

### Folder mapping

```toml
[folder_map]
"INBOX.Drafts" = "INBOX.rascunhos"
"INBOX.Trash" = "INBOX.lixo"
"INBOX.Sent" = "INBOX.enviadas"
```

If a mapped destination mailbox does not exist, it is auto-created via IMAP `CREATE`. If creation fails, the tool reports which mailboxes need manual setup.

- `include`: Mailbox names to consider (default `"*"`).
- `exclude`: Mailbox names to skip (default empty).
- `user_env`: Name of an environment variable to read the user from. Overrides `user` if set.
- `password_env`: Name of an environment variable to read the password from. Overrides `password` if set.
- `insecure`: Skip TLS certificate verification (default `false`).
- `threads`: Number of accounts to process in parallel (default `5`).

## Deployment process

Releases are automated via GitHub Actions (`.github/workflows/build_release.yaml`).

- **Trigger**: Pushing a tag matching `v[0-9]+.[0-9]+.[0-9]+`.
- **Targets**:
  - Linux AMD64 (`mail_sync_amd64`)
  - Windows (`mail_sync.exe`)
  - macOS x86_64 (`mail_sync_darwin`)
- The workflow uses `actions-rs/toolchain@v1` and publishes artifacts with `softprops/action-gh-release@v1`.

## Security considerations

- **Plaintext passwords**: Credentials are stored in plain text in the TOML configuration file. There is no support for environment-variable substitution, secret managers, or keyrings.
- **TLS**: Connections use `native-tls` on port 993. No custom certificate validation or pinning is implemented.
- **Message deduplication**: The sync logic searches the destination mailbox by `Message-ID` header. Messages without a `Message-ID`, with invalid UTF-8 headers, or without a fetchable body are logged as warnings and skipped instead of causing a panic.
- **IMAP injection protection**: `Message-ID` values are escaped before being used in IMAP `SEARCH` queries, preventing command injection.
- **Error handling**: Errors are propagated as `anyhow::Result` and handled gracefully in `main.rs`. `SessionManager` implements `Drop` to ensure IMAP sessions are logged out even on panic or unexpected termination.
- **Credentials**: In addition to plaintext TOML fields, `user_env` and `password_env` can be used to load credentials from environment variables.
