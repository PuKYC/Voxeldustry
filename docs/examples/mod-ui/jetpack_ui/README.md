# Jetpack Mod UI descriptor example

This directory is a registration-only example, not a playable jetpack. The
[manifest](mod.json) declares an action and a public CUSTOM group. The
[sidecar](ui.json) tells the host UI to show an integer fuel meter (maximum 100)
and a toggle whose active indicator reads the boolean `enabled` field. No Lua, native
code, or scene is loaded from the package.

1. Copy this directory into the game's `user://mods/` directory and open the local
   world launcher with an extension built with Mod UI support.
2. Create a new local world with `package:demo_jetpack` selected. Open **Mods** in the
   HUD (or press F4 / gamepad Y). Expect **Fuel —** and a disabled **Jetpack** action marked **Not equipped**:
   nothing in the package supplies fuel, state or input capability.
3. Create another local world without selecting the package. The rows must not
   appear there. Reopen the first world to see them again.

The [headless world probe](../../../../godot-project/test/mod_ui_world_probe.gd)
uses the real extension and this fixture to check selected and unselected worlds,
when the active descriptor becomes visible, session caching, and reopening with
an invalid sidecar. The [UI regression](../../../../godot-project/test/mod_ui_test.gd)
injects fuel, capability and enabled fields to test action controls on both wide
and narrow viewports. For a playable jetpack, gameplay must supply the capability,
consume the action, and synchronize fuel and enabled state.

From the repository root with Godot 4.7.2 on PATH:

```sh
bash ./build.sh
bash tools/ui_check.sh --mod-ui
```
