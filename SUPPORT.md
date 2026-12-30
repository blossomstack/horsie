# Support

Thanks for using Horsie! Here is where to get help and report problems.

## Where to Ask

- **Bug reports & feature requests:** Open an issue in [GitHub Issues](https://github.com/blossomstack/horsie/issues) using the appropriate template.
- **Questions, tips, and design discussions:** Start a thread in [GitHub Discussions](https://github.com/blossomstack/horsie/discussions).
- **Security vulnerabilities:** Do **not** open a public issue. Please report privately following [SECURITY.md](SECURITY.md).

## Helpful Documentation

- [Installation guide](docs/install.md) — downloads, checksum verification, macOS Gatekeeper, updating, and uninstalling.
- [Providers & runtimes](docs/providers.md) — Anthropic, OpenAI/Ollama/oMLX/llama.cpp, Vertex AI, external agent CLIs, key storage, and common connection errors.
- [Contributing policy](CONTRIBUTING.md) — project conventions and build-from-source notes.

## Before Filing a Bug Report

Please include:

- Horsie version (`horsie-server --version` or the macOS app release tag)
- OS and architecture (e.g., macOS Apple Silicon, Linux x86_64)
- Provider or external runtime you are using (never include API keys or tokens)
- Clear steps to reproduce and any relevant error output

> **Reminder:** Please redact API keys, bearer tokens, private paths, and sensitive session content before posting logs or screenshots publicly.

## Pull Request Policy

Horsie is open source under the [MIT License](LICENSE), and **we do not accept external pull requests** (similar to SQLite and Litestream). Issue reports, feature requests, and discussions are very welcome, and forks under the MIT License are always welcome. See [CONTRIBUTING.md](CONTRIBUTING.md) for details.
