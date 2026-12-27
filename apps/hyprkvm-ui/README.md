# hyprKvm desktop UI

Tauri 2 + SvelteKit (static) UI for the edge-kvm backend. It replaces the
egui windows during the migration described in
[`docs/plans/hyprkvm-migration.md`](../../docs/plans/hyprkvm-migration.md).

The backend stays the only owner of sessions, identity, pins and settings
and keeps running when this window closes or crashes. The UI talks to it
over the local Control Endpoint using `crates/edge-control`, and acts only
through the explicit commands and exhaustive `control_request` allowlist in
`src-tauri/src/commands.rs`.

## Status

| Area | State |
| --- | --- |
| Home (status, tiles, Arrangement, Sharing, Devices, Notifications, This computer, Advanced) | Working on Linux against the new backend |
| Add a phone popup | Working on Linux; floats by itself; closing it withdraws the code |
| Files | Settings → Files from phones (save folder via the portal's chooser, ask first); Send files on a phone card with inline progress; the Files popup opens by itself when a phone's offer waits (`--route files`) |
| Confirm computer popup | Not yet: computer pairing still confirms in the egui window (M3) |
| View | Shown as unavailable; not started (M4/M5) |
| Windows | Builds, but the Windows backend has no control endpoint yet, so the UI reports it as not running |

## Develop

```sh
npm install            # copies packages/hypr-ui in (install-links), with its fonts
npm run check          # svelte-check, warnings are errors
npx tauri dev          # Vite dev server + debug app
npx tauri build --no-bundle
```

TypeScript bindings in `src/lib/types.gen.ts` are generated from Rust via
feature-gated `ts-rs`. Verify or regenerate them after editing shared types in
`edge-common`, `edge-control`, or `src-tauri`:

```sh
cargo test --manifest-path src-tauri/Cargo.toml --features ts
UPDATE_TS=1 cargo test --manifest-path src-tauri/Cargo.toml --features ts typescript_bindings_match_rust_types
```

After editing `packages/hypr-ui`, run `npm run ui:refresh` so the copied
package is updated.

The executable is `hyprkvm`. Flags:

- `--route home|view|pair-phone`: which window to show. A second launch
  routes the running instance instead of starting another.
- `--config <path>` (or `EDGE_KVM_CONFIG`): attach only to the backend using
  this settings file. A backend for another portable folder is reported,
  not silently driven.

## Tray

During the migration the backend's tray still opens the egui windows. Set
`EDGE_KVM_DESKTOP_UI=hyprkvm` in the backend's environment (and put
`hyprkvm` next to `edge-receiver-linux`) to have Settings… open Home and
Add phone… open the popup instead. For the user service:

```sh
systemctl --user edit edge-kvm-receiver.service
# [Service]
# Environment=EDGE_KVM_DESKTOP_UI=hyprkvm
```

## Hyprland

The windows have no decorations on Linux; Hyprland's border is the frame.
Every window has the class `hyprkvm` (GTK gives the app one Wayland app ID,
so popups can't have their own class).

The Add a phone popup has a fixed size (equal minimum and maximum), so
Hyprland floats and centres it at 380 × 520 without any window rule; checked
on Hyprland 0.57.2. Home tiles like any other window. To style the popup
further, match it by title:

```lua
hl.window_rule({
    name = "hyprkvm-pair",
    match = { class = "^hyprkvm$", title = "^Add a phone · hyprKvm$" },
    -- e.g. pin = true,
})
```
