# OpenDeck for Corsair Galleon 100 SD (Linux)

> **This is a fork of [OpenDeck](https://github.com/nekename/OpenDeck) by [nekename](https://github.com/nekename) and [Aman Khanna](https://github.com/amankhanna). All credit for the original software goes to them and their contributors. This fork simply adds support for the Corsair Galleon 100 SD keyboard on Linux.**

---

## What is this?

OpenDeck is a desktop application for using stream controller devices like the Elgato Stream Deck on Linux, Windows, and macOS. It supports plugins made for the original Stream Deck SDK, allowing many plugins from the Elgato software ecosystem to be used.

This fork adds support for the **Corsair Galleon 100 SD** on Linux — specifically the 12 individual LCD screen keys on the device. I am not a developer; I just tinkered with the codebase until I got things working. If you own a Galleon 100 SD and use Linux, this might be useful to you.

---

## What works

- ✅ All 12 SD keys display custom images set from OpenDeck
- ✅ Unassigned keys display black (instead of the Corsair firmware default)
- ✅ Button presses correctly trigger OpenDeck actions
- ✅ Images persist on the keys (a repaint loop prevents the Corsair firmware from overriding them)
- ✅ The device is recognised automatically on startup

---

## What doesn't work yet

- ❌ **Main display screen** — The large banner screen at the top of the SD panel is not controlled by this software. It continues to show the Corsair default. This screen does not appear to be accessible via the same protocol used by the 12 keys, and would require further reverse engineering to control.
- ⚠️ **Knobs** — The two knobs are partially detected but not fully implemented. By default they register as button clicks rather than rotary encoders. Every time I tried to properly implement them as encoders, it broke the 12 SD keys. I plan to revisit this in the future, but for now basic functionality is there and the software is fully usable without them.

---

## Installation

### Requirements

- A Debian/Ubuntu-based Linux distribution
- The Corsair Galleon 100 SD keyboard

### Steps

1. Download the latest `.deb` from the [Releases](../../releases) page.
2. Install it:
```bash
   sudo dpkg -i opendeck_*.deb
```
3. Install the udev rules so the device is accessible without root:
```bash
   sudo cp 40-streamdeck.rules /etc/udev/rules.d/
   sudo udevadm control --reload-rules && sudo udevadm trigger
```
4. Unplug and replug your Galleon 100 SD.
5. Launch OpenDeck from your application menu.

---

## Notes

- The udev rules file (`40-streamdeck.rules`) must include entries for both Corsair Galleon USB product IDs (`0x2b18` and `0x2b0c`). The file included in this repo already has them.
- This has only been tested on KDE Plasma on a Debian-based distribution. Other desktop environments should work but have not been tested.
- If you run into issues, try launching OpenDeck from a terminal to see live logs.

---

## Credits

All credit for OpenDeck goes to the original developers:

- [nekename](https://github.com/nekename) — original author and maintainer of OpenDeck
- [Aman Khanna](https://github.com/amankhanna) — co-developer
- The [Tauri](https://github.com/tauri-apps/tauri) framework
- The [elgato-streamdeck](https://github.com/OpenActionAPI/rust-elgato-streamdeck) Rust library
- [Phosphor Icons](https://phosphoricons.com/)

OpenDeck is licensed under the GNU General Public License version 3.0 or later. This fork inherits the same license.

---

## Original README

For full documentation on OpenDeck features, plugin support, and other supported devices, see the [original OpenDeck repository](https://github.com/nekename/OpenDeck).
