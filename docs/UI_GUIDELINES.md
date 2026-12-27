# UI Guidelines

ADB Workbench is a desktop developer utility. Keep the interface compact, direct and clear about what the application knows and what it cannot confirm.

## Components and layout

- Prefer existing Skeleton UI components, semantic presets and theme tokens. Use Tailwind mainly for layout and spacing.
- Use Svelte 5 runes and existing `.svelte.ts` shared-state conventions.
- Keep related controls near their data. Prefer compact toolbars, tables and definition lists over nested cards and repeated headings.
- Adapt to narrower workspace widths rather than forcing a fixed desktop layout.
- Avoid inert controls or presentation for capabilities that are not implemented.

## State and operations

Distinguish loading, empty, success, failure, stale, unsupported and uncertain states. Use authoritative backend results for capability claims. A timeout is not proof that an operation is unsupported, and a positive status check does not guarantee a later request will succeed.

The device tracker is authoritative for connected-device state. Do not add or retarget a device optimistically after a command. Bind asynchronous results to the original identity and view generation; discard stale results after selection changes or disposal. Do not add recurring polling without a clear owner and lifecycle.

Keep safety-critical distinctions visible, including stale data, authorization requirements, pairing versus debugging ports, unsupported actions and uncertain outcomes. Use concise actionable errors. Transient toasts can report explicit operation results, but persistent conditions and recovery guidance belong beside the relevant controls.

## Privacy and security

- Keep pairing codes and secrets in temporary local form state. Never log them or place them in persistent/shared state unnecessarily.
- Render ADB and device output as untrusted text; bound its size and sanitize errors.
- Do not expose arbitrary shell commands or service requests through feature IPC.
- Treat serials, endpoints and transport IDs as transient. A grouped presentation is not an authorization or execution target.
- Existing mappings may belong to another ADB client. Create without rebind and confirm individual removal.
- Preserve uncertain results when a request may have reached ADB without a final response. Do not retry mutations automatically.

## Accessibility

Use semantic headings, labels and status/error roles. Keep keyboard order logical, provide visible focus, and give icon-only controls accessible names. Preserve focus after form errors and move focus deliberately for user-selected workflows. Explain disabled controls when their state is unclear. Confirmation does not replace backend validation.

## Capability-aware UI

Use these meanings consistently:

- **Available:** an authoritative capability or operation check succeeded.
- **Unsupported:** the backend explicitly established that the operation is unsupported.
- **Temporarily unavailable:** a transient failure prevents the operation.
- **Unknown:** no authoritative result is available.

For terminal behavior and platform gates, see [Terminal Architecture](TERMINAL_ARCHITECTURE.md). For ownership and trust boundaries, see [UI Architecture](UI_ARCHITECTURE.md) and [ADB Security](ADB_SECURITY.md).
