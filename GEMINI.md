# DD4X Project Instructions

## Architecture
DD4X is a modular file manager built in Rust.

### Core Components
- **StorageBackend Trait**: Abstract interface for all storage types (Local, OneDrive).
- **Metadata Cache**: SQLite-based cache for fast duplicate detection.
- **Task Manager**: Task-ID based parallel task orchestration with per-task progress,
  cancellation, concurrency limits, queues, and history retention (`src/tui/tasks.rs`).
- **TUI**: Ratatui-based terminal interface with mouse support.
- **RPC Layer (Planned)**: JSON-RPC interface for GUI extensions (currently a placeholder).

### Modularity Rules
- All new storage backends must implement the `StorageBackend` trait.
- Keep UI logic (TUI) separate from storage logic (Core).
- Use `tokio` for all asynchronous operations.

#### Implementing a New StorageBackend
To add a new storage type (e.g., S3, Google Drive):
1.  **Implement the Trait**: Create a new struct in `src/core/` and implement `StorageBackend`.
    - `list_directory`: Return file metadata for a given path.
    - `get_metadata`: Return metadata for a single file/directory.
    - `calculate_hash`: Provide a unique hash (BLAKE3 for local, or backend-provided hashes like SHA1 for OneDrive).
    - `read_file`: Return the raw bytes of a file.
    - `delete_file`: Permanently remove a file.
2.  **Add Configuration**: Update `src/core/config.rs` to include settings for the new backend.
3.  **Update Factory**: Ensure the TUI can instantiate the new backend based on the current path or configuration.

### Testing Standards
- Follow TDD: Write tests before implementation.
- Target 80%+ coverage using `cargo-tarpaulin`.
- Mock external APIs (OneDrive) in tests.

### Implementation Guidelines
- Use `blake3` for fast hashing.
- Ensure all file operations are safe and handle errors gracefully.
- Support Sixel/iTerm2 for image previews where available (Planned).
