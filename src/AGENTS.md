# Frontend instructions

Root instructions apply. Read `../docs/PROJECT_STATUS.md`, `../docs/ROADMAP.md`, `../docs/UI_ARCHITECTURE.md` and `../docs/UI_GUIDELINES.md` before changing application UI or shared state.

- Use Svelte 5 runes (`$state`, `$derived`, `$effect`) and the current component conventions; do not add legacy Svelte stores.
- Reuse shared rune modules under `lib/state/` as the sole frontend owner for runtime, server, tracker/device, installer, connectivity, mDNS and workbench snapshots. Components own only transient view/form state.
- Use Skeleton UI components and semantic presets. Use Tailwind primarily for layout and spacing, not as a replacement design system.
- Keep Tauri IPC in typed wrappers under `lib/utils/adb.utils.ts` with contracts in `lib/types/adb.types.ts`. Do not resolve executables or duplicate backend validation in TypeScript.
- Consume authoritative revisioned snapshots and events. Guard requests with existing generation/revision patterns; ignore stale results after selection/context changes and dispose listeners.
- Reuse components and dialogs. Keep runtime selection, custom executable validation, installer progress and activation in the shared runtime workflow.
- Disable unavailable actions for clear user feedback while retaining recovery/settings access. Backend admission remains authoritative.
- Avoid unrelated redesign, new UI state owners, frontend polling or new dependencies without approval.
- Add focused synthetic policy checks to existing scripts when appropriate. The approved Vitest 5 + Svelte Testing Library + jsdom foundation is available. QA-R3b through QA-R3e cover mounted Add Device, terminal and Connectivity production behavior, including terminal acknowledgement lifecycle and mapping selection/continuity changes. AUD-01 synthetic coverage is remediated; native WebKitGTK/WebView2 acceptance remains separate. Do not add browser tooling or dependencies without approval; QA-R3e found no concrete browser-only requirement warranting another framework.

Use `npm run check`, `npm run lint`, `npm run build`, and the applicable `node --experimental-strip-types scripts/verify-*.ts` policy checks. See `../docs/TESTING.md` for the full suite and the live-probe warning.
