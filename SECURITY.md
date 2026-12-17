# Security Policy

## Security Design Principles

Swoop is an interactive desktop AI agent capable of live screen perception and OS-level mouse/keyboard control. Because an AI agent operating a live desktop carries real operational risk, Swoop is engineered around **Defense in Depth**:

1. **Deterministic Local Policy Engine (`swoop-policy`)**: High-stakes actions (sending messages/emails, deleting files, financial checkouts, destructive terminal commands) and blocked/sensitive applications are enforced locally by a deterministic policy engine—not left solely to model prompts.
2. **Privacy Masking Before Upload**: Sensitive processes and protected windows (e.g., password managers, banking portals, user-configured rules) can be automatically masked out before any screenshot leaves the machine.
3. **Context Isolation & Prompt Injection Defense**: Screen observations and window titles are strictly treated as untrusted data. Persistent user preferences, safety policies, and MCP tool registrations can never be modified by on-screen content.
4. **Native Encrypted Secret Storage**: API keys and OAuth tokens are stored via OS-native encrypted credential storage (Windows DPAPI / Credential Manager; macOS Keychain on roadmap) and are never written in plaintext to config files or logs.
5. **Hardware-Level Emergency Stop (Kill Switch)**: Pressing `Esc` twice (or clicking Stop) is handled directly by a dedicated local input-hook thread, bypassing model queues to halt execution immediately and release any held modifier keys (`Ctrl` / `Alt` / `Shift` / `Win`) or mouse buttons.
6. **Zero Telemetry by Default**: Swoop runs locally with no central tracking server. Data is transmitted only to the model providers and MCP servers explicitly configured by the user.

## Supported Versions

| Version | Supported |
| --- | --- |
| `0.1.x` (Active Development) | ✅ Yes |

## Reporting a Vulnerability

If you discover a security vulnerability in Swoop (such as a policy bypass, secret leakage, prompt-injection privilege escalation, or unintended input execution), **please do not open a public issue**.

Instead, report it privately via GitHub Security Advisories:

- 👉 **[Report a vulnerability privately](https://github.com/LingWei888/Swoop/security/advisories/new)**

Please include as much of the following as possible:

1. A clear description of the vulnerability and its potential impact;
2. Step-by-step reproduction instructions (or a minimal PoC);
3. Your Swoop version, operating system version, and relevant provider/policy configuration (with all API keys redacted);
4. Suggested mitigation or fix, if you have one.

We aim to acknowledge all security reports within **72 hours** and will coordinate disclosure and remediation with you.
