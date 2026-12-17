# Security Policy

## Experimental Status

**The Dam Browser (TDB)** and its underlying **SlopBrowse** engine are experimental software built primarily by AI coding agents steered by a human.

While web content runs in OS-sandboxed per-site renderer processes by default (`Landlock`/`seccomp-bpf` on Linux; lockdown-level restricted low-integrity token, separate desktop, and Job Object on Windows; plus an isolated `--media-process` and ChaCha20-Poly1305 encrypted cookie storage), the custom Rust, JavaScript/JIT, WebAssembly, image, and media engines have **not** undergone an independent third-party security audit.

**Do not use TDB for online banking, sensitive accounts, or daily-driver passwords.**

## Reporting a Vulnerability

If you find a security issue — sandbox escape, memory safety bug, IPC/URL spoofing, or parser crash:

- Please use **GitHub Security Advisories** ("Report a vulnerability" under the Security tab of this repository) rather than opening a public issue.
- Include a minimal reproduction (HTML/JS snippet, file, or URL), your OS, and the output of `slopbrowse --version`.

Because this is a hobby/experimental project, there is no bug bounty program or SLA, but valid reports are appreciated and will be addressed on a best-effort basis.
