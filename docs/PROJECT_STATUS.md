# Project Status

ADB Workbench is in active development. Its core runtime management, device connectivity, TCP port mapping and managed ADB console capabilities are implemented. Linux is the primary development and practical testing platform. Windows is a product target, but native Windows and WebView2 acceptance remains incomplete.

Automated quality work is current through the final review on 27 December 2026: 370 enabled Rust tests passed (four opt-in benchmarks were ignored), along with 75 frontend tests across 21 files. Type checks, lint, production build and synthetic policy checks passed. Those results do not establish native application or device acceptance.

The main open acceptance areas are native WebKitGTK/WebView2 behavior, remaining practical device and connectivity scenarios, Linux interactive shell lifecycle details, and native Windows ConPTY validation and activation. The Windows shell remains disabled. Some wireless discovery responses and some reported global-console scenarios remain unresolved or unreported.

For capability-by-capability implementation and planned work, see the [Product Roadmap](ROADMAP.md). Test categories and boundaries are in [Testing](TESTING.md).
