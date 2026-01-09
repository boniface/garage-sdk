# Changelog

All notable changes to this project will be documented in this file.

## [Unreleased]

## [0.1.1] - 2026-01-09

### Added
- Config loading from secret files, env fallback, and customizable secret filename mapping (prefix/suffix/builder).
- Download buffering vs streaming behavior with size limits and tests.
- Extensibility hooks for downloader/storage/key generation.
- Makefile `help` target and default goal.
- Documentation for K8s env/secret usage, module layout, changelog workflow, and the background deployment guide links.

### Changed
- Refactored codebase into modular subdirectories with minimal `mod.rs` files.
- Updated MSRV to Rust 1.92 and Edition 2024.
- Simplified dependency features and example gating.
- Updated repository URLs and author email.

### Fixed
- GitHub Actions rust toolchain install and Dependabot config issues.
- README badges to point at the new repo.
