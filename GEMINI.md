# DD4X Project Instructions

## Architecture
DD4X is a modular file manager built in Rust.

### Core Components
- **StorageBackend Trait**: Abstract interface for all storage types (Local, OneDrive).
- **Metadata Cache**: SQLite-based cache for fast duplicate detection.
- **TUI**: Ratatui-based terminal interface with mouse support.
- **RPC Layer (Planned)**: JSON-RPC interface for GUI extensions (currently a placeholder).

### Modularity Rules
- All new storage backends must implement the `StorageBackend` trait.
- Keep UI logic (TUI) separate from storage logic (Core).
- Use `tokio` for all asynchronous operations.

### Testing Standards
- Follow TDD: Write tests before implementation.
- Target 80%+ coverage using `cargo-tarpaulin`.
- Mock external APIs (OneDrive) in tests.

### Implementation Guidelines
- Use `blake3` for fast hashing.
- Ensure all file operations are safe and handle errors gracefully.
- Support Sixel/iTerm2 for image previews where available (Planned).
