# AgentControll — User-Ready Product TODO

This checklist tracks remaining work to take **AgentControll** from a developer-focused CLI/TUI (`v1.0.13`) to a polished, broad-audience user-ready product. See [docs/ROADMAP.md](docs/ROADMAP.md) for the versioned engineering roadmap.

## Current Baseline
- [x] Core control-plane daemon (`agentcontrold`), CLI (`ac`), TUI (`ac-tui`), SQLite event store, PTY isolation, and multi-account hand-off (`v1.0.13`, `cargo test --workspace` passing).

## Consumer / User-Ready Product Checklist

- [x] **Cross-Platform Parity (Native Windows)**
  - [x] Abstract POSIX Unix domain sockets (`AF_UNIX`), runtime paths, and POSIX process signals (`SIGSTOP`, `SIGCONT`, `SIGWINCH`) so Windows runs natively without requiring WSL2.
- [x] **Session Presets, Sandboxing & Notifications**
  - [x] Implement reusable session templates/presets (`v1.1.0` F10) and Claude Code multi-account profile isolation (`ADR-014`).
  - [x] Implement kernel-enforced filesystem sandboxing (Linux Landlock / `bubblewrap`) so untrusted agent edits stay strictly scoped to the workspace.
  - [x] Add desktop notifications and webhook alerts for `HumanInterventionRequired`, `SessionCrashed`, and `QuotaExhausted`.
- [x] **Consumer UX & Packaging**
  - [x] Add a localhost Web Companion dashboard (`v2.0.0` F3) and guided `ac init` onboarding wizard for first-time account/workspace setup.
  - [x] Clean up untracked `__pycache__/` artifacts (add `__pycache__/` and `*.pyc` to `.gitignore`) and configure signed binaries / distro packages (`PKGBUILD`, `.deb`, `.rpm`, Homebrew, Windows `.msi`) via GitHub Releases (`packaging/` and `.github/workflows/release.yml`, with signing conditional on repository secrets and build provenance attestation via `actions/attest-build-provenance`).
