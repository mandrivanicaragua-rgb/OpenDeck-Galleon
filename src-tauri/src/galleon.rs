use crate::events::inbound;

use base64::Engine as _;
use hidapi::{HidApi, HidDevice};
use std::collections::{HashMap, HashSet};
use std::sync::{Arc, LazyLock, Mutex};
use tokio::sync::RwLock;

const GALLEON_VENDOR_ID: u16 = 0x1b1c;
// The Galleon 100 SD exposes two separate USB product IDs on the same physical device:
//   0x2b18 "CORSAIR GALLEON 100 SD"  — SD panel, iface 0 accepts image writes
//   0x2b0c "CORSAIR GALLEON 100 SD Mechanical Gaming Keyboard" — keyboard, iface 0 sends button reports
// Both share the same serial number (the 0x2b0c serial has a long prefix; 0x2b18 serial is the suffix).
const GALLEON_DISPLAY_PRODUCT_ID: u16 = 0x2b18;
const GALLEON_KEYBOARD_PRODUCT_ID: u16 = 0x2b0c;

const GALLEON_IMAGE_WIDTH: u32 = 144;
const GALLEON_IMAGE_HEIGHT: u32 = 144;
const GALLEON_HID_PACKET_SIZE: usize = 1024;
const GALLEON_IMAGE_HEADER_SIZE: usize = 8;
const GALLEON_IMAGE_CHUNK_SIZE: usize = GALLEON_HID_PACKET_SIZE - GALLEON_IMAGE_HEADER_SIZE;

// The Galleon firmware periodically repaints its built-in numpad overlay over
// whatever we write to the display.  Re-sending our images at this interval
// keeps them visible.
const GALLEON_REPAINT_INTERVAL_MS: u64 = 500;

static GALLEON_DEVICES: LazyLock<RwLock<HashSet<String>>> =
LazyLock::new(|| RwLock::new(HashSet::new()));

static GALLEON_DISPLAYS: LazyLock<RwLock<HashMap<String, Arc<Mutex<HidDevice>>>>> =
LazyLock::new(|| RwLock::new(HashMap::new()));

// Per-device, per-lcd-key JPEG cache so the repaint loop can re-send without
// re-encoding.
static GALLEON_LAST_IMAGES: LazyLock<RwLock<HashMap<String, HashMap<u8, Vec<u8>>>>> =
LazyLock::new(|| RwLock::new(HashMap::new()));

// Tracks which devices already have a repaint loop running.
static GALLEON_REPAINTERS: LazyLock<RwLock<HashSet<String>>> =
LazyLock::new(|| RwLock::new(HashSet::new()));

// Each entry maps a raw button index (position in this slice) to the
// (byte_offset, bit_mask) that indicates whether that button is pressed
// inside a 0x0d HID report.
#[allow(dead_code)]
const BUTTON_MAP: &[(usize, u8)] = &[
	(13, 0x20),
	(13, 0x10),
	(13, 0x08),
	(13, 0x04),
	(13, 0x02),
	(13, 0x01),
	(12, 0x80),
	(12, 0x40),
	(12, 0x20),
	(12, 0x10),
	(13, 0x40),
	(13, 0x80),
	(14, 0x40),
];

// Converts a raw BUTTON_MAP index to the OpenDeck logical position (the slot
// number shown in the OpenDeck UI). Returns None for unmapped buttons.
#[allow(dead_code)]
fn translate_button(raw: usize) -> Option<u8> {
	match raw {
		2  => Some(0),
		1  => Some(1),
		0  => Some(2),
		5  => Some(3),
		4  => Some(4),
		3  => Some(5),
		8  => Some(6),
		7  => Some(7),
		6  => Some(8),
		11 => None,       // encoder press — no OpenDeck slot
		10 => Some(10),
		9  => Some(11),
		_  => None,
	}
}

// Maps HID keyboard usage codes (sent by the 0x2b0c keyboard product) to
// OpenDeck logical positions.  Press each SD key with logging enabled and
// read "GALLEON: unmapped keycode 0xNN" to fill in this table.
//
// The SD panel default page sends numpad keys when in numpad mode.
// Typical numpad HID codes: KP1=0x59, KP2=0x5a, KP3=0x5b, KP4=0x5c,
//   KP5=0x5d, KP6=0x5e, KP7=0x5f, KP8=0x60, KP9=0x61, KP0=0x62,
//   KPEnter=0x58, KP+=0x57, KP-=0x56, KP*=0x55, KP/=0x54, KP.=0x63
#[allow(dead_code)]
fn translate_hid_keycode(keycode: u8) -> Option<u8> {
	match keycode {
		// Fill these in based on "GALLEON: unmapped keycode 0xNN" log output.
		// Press each physical SD key and note which keycode it produces,
		// then map it to the OpenDeck position (0-11) you want it to trigger.
		//
		// Example entries (update with your actual observed keycodes):
		0x59 => Some(0),  // KP1
		0x5a => Some(1),  // KP2
		0x5b => Some(2),  // KP3
		0x5c => Some(3),  // KP4
		0x5d => Some(4),  // KP5
		0x5e => Some(5),  // KP6
		0x5f => Some(6),  // KP7
		0x60 => Some(7),  // KP8
		0x61 => Some(8),  // KP9
		0x62 => Some(9),  // KP0
		0x58 => Some(10), // KPEnter
		0x63 => Some(11), // KP.
		_    => None,
	}
}

// Converts an OpenDeck logical key position to the LCD key index the Galleon
// display firmware expects.  Position 0 maps to LCD key 3; all others pass
// through unchanged.
fn translate_lcd_key(position: u8) -> u8 {
	// SD panel positions map directly to LCD key indices.
	position
}

#[allow(dead_code)]
fn button_is_pressed(report: &[u8], button_index: usize) -> bool {
	let Some((byte_index, bit_mask)) = BUTTON_MAP.get(button_index) else {
		return false;
	};
	report
	.get(*byte_index)
	.map(|byte| byte & bit_mask != 0)
	.unwrap_or(false)
}

fn build_press_event(
	device_id: &str,
	position: u8,
) -> inbound::PayloadEvent<inbound::devices::PressPayload> {
	inbound::PayloadEvent {
		payload: inbound::devices::PressPayload {
			device: device_id.to_owned(),
			position,
		},
	}
}

#[allow(dead_code)]
async fn process_button_report(
	device_id: &str,
	previous_report: &mut [u8; 64],
	current_report: &[u8],
) {
	for button_index in 0..BUTTON_MAP.len() {
		let was_pressed = button_is_pressed(previous_report, button_index);
		let is_pressed  = button_is_pressed(current_report,  button_index);

		if was_pressed == is_pressed {
			continue;
		}

		let Some(position) = translate_button(button_index) else {
			println!("GALLEON: unmapped raw button {}", button_index);
			continue;
		};

		println!(
			"GALLEON: raw button {} -> OpenDeck position {} {}",
		   button_index, position,
		   if is_pressed { "down" } else { "up" }
		);

		let result = if is_pressed {
			inbound::devices::key_down(build_press_event(device_id, position)).await
		} else {
			inbound::devices::key_up(build_press_event(device_id, position)).await
		};

		if let Err(error) = result {
			println!("GALLEON: failed to process button event: {error}");
			log::warn!("Failed to process Galleon button event: {error}");
		}
	}

	previous_report.fill(0);
	let len = current_report.len().min(previous_report.len());
	previous_report[..len].copy_from_slice(&current_report[..len]);
}

async fn register_device(device_id: &str, name: String) -> Result<(), anyhow::Error> {
	println!("GALLEON: registering device id={device_id}, name={name}");

	crate::events::inbound::devices::register_device(
		"",
		crate::events::inbound::PayloadEvent {
			payload: crate::shared::DeviceInfo {
				id:          device_id.to_owned(),
													 plugin:      String::new(),
													 name,
													 rows:        4,
													 columns:     3,
													 encoders:    0,
													 touchpoints: 0,
													 r#type:      1,
			},
		},
	)
	.await
}

async fn deregister_device(device_id: &str) {
	println!("GALLEON: deregistering device {device_id}");

	let _ = crate::events::inbound::devices::deregister_device(
		"",
		crate::events::inbound::PayloadEvent {
			payload: device_id.to_owned(),
		},
	)
	.await;

	GALLEON_DEVICES.write().await.remove(device_id);
	GALLEON_DISPLAYS.write().await.remove(device_id);
	GALLEON_LAST_IMAGES.write().await.remove(device_id);
	GALLEON_REPAINTERS.write().await.remove(device_id);
}

// The read loop runs on a dedicated OS thread (via std::thread::spawn) rather
// than inside tokio::spawn + block_in_place.  This isolates the blocking HID
// read() call from the tokio thread pool entirely, so the repaint loop's
// spawn_blocking calls cannot starve or delay button event processing.
#[allow(dead_code)]
fn read_loop(device_id: String, device: HidDevice, rt: tokio::runtime::Handle) {
	println!("GALLEON: read loop started for {device_id}");

	if let Err(e) = device.set_blocking_mode(true) {
		println!("GALLEON: warning - could not set blocking mode for {device_id}: {e}");
	}
	let mut previous_report = [0u8; 64];

	loop {
		let mut report = [0u8; 64];

		let read_result = device.read_timeout(&mut report, 1000);

		let bytes_read = match read_result {
			Ok(n)      => n,
			Err(error) => {
				println!("GALLEON: read error for {device_id} (thread exiting): {error}");
				log::warn!("Galleon read error for {device_id}: {error}");
				break;
			}
		};

		if bytes_read == 0 {
			// Timeout with no data — normal, just loop again.
			continue;
		}

		println!(
			"GALLEON: report from {device_id}, bytes={}, data={:02x?}",
		   bytes_read, &report[..bytes_read]
		);

		match report[0] {
			0x0d => {
				// Corsair custom bitmask report (0x2b18 interface 1 format).
				rt.block_on(process_button_report(
					&device_id,
					&mut previous_report,
					&report[..bytes_read],
				));
			}
			0x01 if bytes_read >= 3 => {
				// Standard HID keyboard report from the 0x2b0c keyboard product.
				// Format: [0x01, modifier, keycode, 0, 0, 0, 0, 0]
				// A keycode of 0 means key released.
				let keycode = report[2];
				let was_zero = previous_report[2] == 0;
				let is_zero  = keycode == 0;

				if was_zero && !is_zero {
					// Key pressed — keycode appeared
					println!("GALLEON KEY DOWN: keycode=0x{:02x} ({:?})", keycode, &report[..bytes_read]);
					if let Some(position) = translate_hid_keycode(keycode) {
						println!("GALLEON: keycode 0x{:02x} -> OpenDeck position {}", keycode, position);
						let event = build_press_event(&device_id, position);
						if let Err(e) = rt.block_on(inbound::devices::key_down(event)) {
							println!("GALLEON: key_down error: {e}");
						}
					} else {
						println!("GALLEON: unmapped keycode 0x{:02x} — press each SD key and note this value", keycode);
					}
				} else if !was_zero && is_zero {
					// Key released — keycode went to 0
					let prev_keycode = previous_report[2];
					println!("GALLEON KEY UP: keycode=0x{:02x}", prev_keycode);
					if let Some(position) = translate_hid_keycode(prev_keycode) {
						let event = build_press_event(&device_id, position);
						if let Err(e) = rt.block_on(inbound::devices::key_up(event)) {
							println!("GALLEON: key_up error: {e}");
						}
					}
				}

				previous_report.fill(0);
				let len = bytes_read.min(previous_report.len());
				previous_report[..len].copy_from_slice(&report[..len]);
			}
			0x0e => {
				println!(
					"GALLEON: encoder/media report ignored: {:02x?}",
			 &report[..bytes_read]
				);
			}
			_ => {
				println!("GALLEON: unhandled report: {:02x?}", &report[..bytes_read]);
				log::debug!("Unhandled Galleon report: {:02x?}", &report[..bytes_read]);
			}
		}
	}

	rt.block_on(deregister_device(&device_id));
}

fn build_device_id(serial: Option<&str>) -> String {
	// Both product IDs share the same physical device. The keyboard product
	// (0x2b0c) has a long serial like "730A9783C6AB8B53B1CFFC55C1D33E93"
	// while the display product (0x2b18) has a short serial "CFFC55C1D33E93".
	// The short serial is always the last 14 characters of the long one.
	// We normalise to the last 14 chars so both map to the same device_id.
	let s = serial.unwrap_or("unknown");
	let normalised = if s.len() > 14 { &s[s.len() - 14..] } else { s };
	format!("ga-{}", normalised)
}

// Spawns a background task that re-sends every cached image at
// GALLEON_REPAINT_INTERVAL_MS to prevent the Galleon firmware from
// restoring its built-in numpad overlay over our images.
async fn start_repaint_loop(device_id: String) {
	{
		let mut repainters = GALLEON_REPAINTERS.write().await;
		if repainters.contains(&device_id) {
			println!("GALLEON IMAGE: repaint loop already running for {device_id}");
			return;
		}
		repainters.insert(device_id.clone());
	}

	println!("GALLEON IMAGE: starting repaint loop for {device_id}");

	tokio::spawn(async move {
		loop {
			tokio::time::sleep(std::time::Duration::from_millis(
				GALLEON_REPAINT_INTERVAL_MS,
			))
			.await;

			let display_exists = {
				let displays = GALLEON_DISPLAYS.read().await;
				displays.contains_key(&device_id)
			};

			if !display_exists {
				println!(
					"GALLEON IMAGE: stopping repaint loop for {device_id}, display missing"
				);
				GALLEON_REPAINTERS.write().await.remove(&device_id);
				break;
			}

			let cached_images = {
				let last_images = GALLEON_LAST_IMAGES.read().await;
				last_images.get(&device_id).cloned()
			};

			let Some(cached_images) = cached_images else {
				continue;
			};

			if cached_images.is_empty() {
				continue;
			}

			for (lcd_key, jpeg) in cached_images {
				if let Err(error) =
					write_jpeg_to_display(&device_id, lcd_key, &jpeg).await
					{
						println!(
							"GALLEON IMAGE: repaint failed device={} key={} error={}",
			   device_id, lcd_key, error
						);
					}
			}
		}
	});
}

async fn open_display_interface(api: &HidApi, info: &hidapi::DeviceInfo) {
	let device_id = build_device_id(info.serial_number());

	if GALLEON_DISPLAYS.read().await.contains_key(&device_id) {
		println!("GALLEON: display already opened for {device_id}");
		start_repaint_loop(device_id).await;
		return;
	}

	println!("GALLEON: trying to open display interface for {device_id}");

	let display = match info.open_device(api) {
		Ok(device) => {
			println!("GALLEON: opened display interface for {device_id}");
			device
		}
		Err(error) => {
			println!(
				"GALLEON: failed to open display interface for {device_id}: {error}"
			);
			log::warn!(
				"Failed to open Galleon display interface for {device_id}: {error}"
			);
			return;
		}
	};

	GALLEON_DISPLAYS
	.write()
	.await
	.insert(device_id.clone(), Arc::new(Mutex::new(display)));

	start_repaint_loop(device_id).await;
}

// Opens a second handle to the 0x2b18 display interface SOLELY for reading
// button-press reports. The display's hidraw node sends a 256-byte bitmask
// report (report ID 0x01, bytes 4-15 = bitmask, one bit per key) whenever an
// SD key is pressed or released. Key index = (byte_offset - 4) for set bytes.
async fn open_button_interface_display(api: &HidApi, info: &hidapi::DeviceInfo) {
	let device_id = build_device_id(info.serial_number());

	if GALLEON_DEVICES.read().await.contains(&device_id) {
		println!("GALLEON: button reader already open for {device_id}");
		return;
	}

	println!("GALLEON: opening display button reader for {device_id}");

	let device = match info.open_device(api) {
		Ok(d) => { println!("GALLEON: opened display button reader for {device_id}"); d }
		Err(e) => {
			println!("GALLEON: failed to open display button reader: {e}");
			return;
		}
	};

	let name = info.product_string().unwrap_or("Corsair Galleon 100 SD").to_owned();
	match register_device(&device_id, name).await {
		Ok(_) => println!("GALLEON: registered {device_id}"),
		Err(e) => {
			println!("GALLEON: failed to register {device_id}: {e}");
			return;
		}
	}

	GALLEON_DEVICES.write().await.insert(device_id.clone());

	let rt = tokio::runtime::Handle::current();
	let device_id_for_thread = device_id.clone();
	std::thread::spawn(move || read_loop_display(device_id_for_thread, device, rt));

	// Also start the left-knob reader (reads from /dev/input/event* for NUMLOCK).
	let rt2 = tokio::runtime::Handle::current();
	let did2 = device_id.clone();
	std::thread::spawn(move || read_loop_left_knob(did2, rt2));
}

// Read loop for button events from the 0x2b18 display interface.
// Reports are 256 bytes. Bytes 4-15 form a bitmask; each byte that is non-zero
// indicates a key press. The OpenDeck position = (byte_index - 4).
// A report with all zeros in bytes 4-15 is a key release.
fn read_loop_display(device_id: String, device: HidDevice, rt: tokio::runtime::Handle) {
	println!("GALLEON: display button read loop started for {device_id}");

	if let Err(e) = device.set_blocking_mode(true) {
		println!("GALLEON: warning - could not set blocking mode: {e}");
	}

	let mut prev_pressed: Option<u8> = None;

	loop {
		let mut report = [0u8; 256];
		let bytes_read = match device.read(&mut report) {
			Ok(n) => n,
			Err(e) => {
				println!("GALLEON: display button read error for {device_id}: {e}");
				break;
			}
		};

		if bytes_read < 16 || report[0] != 0x01 {
			continue;
		}

		// Find the set byte in bytes 4-15 (bitmask).
		let mut pressed_key: Option<u8> = None;
		for b in 4usize..16usize.min(bytes_read) {
			if report[b] != 0 {
				pressed_key = Some((b - 4) as u8);
				break;
			}
		}

		match (prev_pressed, pressed_key) {
			(None, Some(pos)) => {
				// Key down
				println!("GALLEON DISPLAY KEY DOWN: position={pos}");
				let event = build_press_event(&device_id, pos);
				if let Err(e) = rt.block_on(inbound::devices::key_down(event)) {
					println!("GALLEON: key_down error: {e}");
				}
				prev_pressed = Some(pos);
			}
			(Some(pos), None) => {
				// Key up
				println!("GALLEON DISPLAY KEY UP: position={pos}");
				let event = build_press_event(&device_id, pos);
				if let Err(e) = rt.block_on(inbound::devices::key_up(event)) {
					println!("GALLEON: key_up error: {e}");
				}
				prev_pressed = None;
			}
			_ => {}
		}
	}

	rt.block_on(deregister_device(&device_id));
}


// Reads left-knob rotation events from the Linux input subsystem.
// The left knob shows up as KEY_NUMLOCK (keycode 69) on /dev/input/event15,
// but the exact node can vary. We scan for the Galleon keyboard event device.
// Left rotation and right rotation both emit KEY_NUMLOCK — we distinguish
// direction by reading the MSC_SCAN value: 0x70052 = left, 0x70053 = right.
// (Same scan code maps to both directions; the kernel only exposes NUMLOCK.)
// Since we can't distinguish direction from a single NUMLOCK event alone,
// we instead use the raw HID scan codes via the MSC_SCAN event:
//   0x70052 = numpad - (rotate left) — actually both are 0x70053 NUMLOCK
// In practice the knob sends: rotate-right = KEY_NUMLOCK down+up,
//                              rotate-left  = KEY_NUMLOCK down+up (same!)
// So we need to read the raw hidraw report instead for direction.
// The 0x2b0c hidraw sends: [01, 00, keycode, ...] and for the knob it may
// send consumer usage codes on a different report ID.
// For now: we read /dev/input/event15 and on each KEY_NUMLOCK keydown we
// also check if MSC_SCAN value was 0x70052 (left) or 0x70053 (right).
fn read_loop_left_knob(device_id: String, rt: tokio::runtime::Handle) {
	use std::io::Read;

	// Find the two Galleon event nodes (skip the main keyboard at event13).
	// event15 = left knob (sends KEY_NUMLOCK for click, and rotation keycodes)
	// event16 = right knob (sends KEY_VOLUMEUP/DOWN + KEY_MUTE)
	// We read event15 for the left knob. Rotation events may appear as
	// adjacent numpad keys or as consumer codes — we log everything to discover.
	let node = match find_galleon_knob_event_node() {
		Some(n) => n,
		None => {
			println!("GALLEON KNOB: could not find left knob event node");
			return;
		}
	};

	println!("GALLEON KNOB: reading left knob from {node}");

	let mut file = match std::fs::File::open(&node) {
		Ok(f) => f,
		Err(e) => {
			println!("GALLEON KNOB: failed to open {node}: {e}");
			return;
		}
	};

	let mut buf = [0u8; 24];
	let mut last_scan: u32 = 0;

	loop {
		if file.read_exact(&mut buf).is_err() {
			break;
		}

		let ev_type = u16::from_ne_bytes([buf[16], buf[17]]);
		let ev_code = u16::from_ne_bytes([buf[18], buf[19]]);
		let ev_value = i32::from_ne_bytes([buf[20], buf[21], buf[22], buf[23]]);

		// Capture MSC_SCAN for direction detection
		if ev_type == 4 && ev_code == 4 {
			last_scan = ev_value as u32;
			println!("GALLEON KNOB: MSC_SCAN=0x{last_scan:05x}");
		}

		// Log all key-down events so we can map them
		if ev_type == 1 && ev_value == 1 {
			println!("GALLEON KNOB: key down code={ev_code} scan=0x{last_scan:05x}");

			// KEY_NUMLOCK (69) with scan 0x70053 = click
			// Rotation keycodes: discover from log output first.
			// Common possibilities for knob rotation on Corsair devices:
			//   KEY_LEFT (105) / KEY_RIGHT (106)
			//   KEY_PAGEUP (104) / KEY_PAGEDOWN (109)
			//   REL_WHEEL via EV_REL
			//   Consumer: scan c00b6 (prev) / c00b5 (next) — but those are on right knob
			// For now, handle what we know:
			let direction: Option<i16> = match ev_code {
				// If rotation sends adjacent numpad keys:
				98  => Some(-1), // KEY_KPSLASH — rotate left guess
				55  => Some(1),  // KEY_KPASTERISK — rotate right guess
				// Explicit scan-code-based direction for KEY_NUMLOCK:
				// (when we discover the actual codes from the log, fill in here)
				69 if last_scan == 0x70052 => Some(-1), // left
				69 if last_scan == 0x70053 => None,     // click, not rotation
				_ => None,
			};

			if let Some(dir) = direction {
				let did = device_id.clone();
				rt.block_on(async move {
					if let Err(e) = switch_profile_by_offset(&did, dir).await {
						println!("GALLEON KNOB: profile switch error: {e}");
					}
				});
			}
		}

		// Handle EV_REL (type=2) in case knob sends relative events
		if ev_type == 2 && ev_code == 8 { // REL_WHEEL
			let dir = if ev_value > 0 { 1i16 } else { -1i16 };
			println!("GALLEON KNOB: REL_WHEEL value={ev_value} dir={dir}");
			let did = device_id.clone();
			rt.block_on(async move {
				if let Err(e) = switch_profile_by_offset(&did, dir).await {
					println!("GALLEON KNOB: profile switch error: {e}");
				}
			});
		}
	}

	println!("GALLEON KNOB: left knob reader exited for {device_id}");
}

fn find_galleon_knob_event_node() -> Option<String> {
	// Scan /sys/class/input/event*/device/name for the Galleon keyboard device
	// that is NOT the consumer-control (volume) node.
	// The left knob appears on the node whose name is exactly
	// "CORSAIR GALLEON 100 SD Mechanical Gaming Keyboard" (or similar)
	// and is NOT the same node as the right knob (Consumer Control).
	for i in 0..32 {
		let name_path = format!("/sys/class/input/event{i}/device/name");
		if let Ok(name) = std::fs::read_to_string(&name_path) {
			let name = name.trim();
			// The left knob node: keyboard product, not consumer control
			if name.contains("GALLEON") && !name.to_lowercase().contains("consumer") {
				// Check it's not the main keyboard (event13 which is the full keyboard)
				// by verifying it has numlock in its key capabilities.
				let node = format!("/dev/input/event{i}");
				// Try to open it — if we can, use it. The first Galleon keyboard
				// node that isn't event13 (the main keyboard) should be event15.
				if let Ok(_f) = std::fs::File::open(&node) {
					println!("GALLEON KNOB: candidate node {node} name={name}");
					// Heuristic: skip event13 (main keyboard), take the next one.
					if i >= 14 {
						return Some(node);
					}
				}
			}
		}
	}
	None
}

async fn switch_profile_by_offset(device_id: &str, offset: i16) -> Result<(), anyhow::Error> {
	use crate::store::profiles::{acquire_locks_mut, get_device_profiles};
	use tauri::{Emitter, Manager};

	let profiles = get_device_profiles(device_id)?;
	if profiles.is_empty() {
		return Ok(());
	}

	let mut locks = acquire_locks_mut().await;
	let current = locks.device_stores.get_selected_profile(device_id)?;
	let current_idx = profiles.iter().position(|p| p == &current).unwrap_or(0);

	let count = profiles.len() as i16;
	let new_idx = ((current_idx as i16 + offset).rem_euclid(count)) as usize;
	let new_profile = profiles[new_idx].clone();

	println!("GALLEON KNOB: switching profile {current} -> {new_profile}");
	locks.device_stores.set_selected_profile(device_id, new_profile.clone())?;
	drop(locks);

	// Emit the switch_profile event directly, bypassing the private misc module.
	let app = crate::APP_HANDLE.get().unwrap();
	app.get_webview_window("main")
	.unwrap()
	.emit("switch_profile", serde_json::json!({
		"device": device_id,
		"profile": new_profile,
	}))?;

	Ok(())
}

#[allow(dead_code)]
async fn open_button_interface(api: &HidApi, info: &hidapi::DeviceInfo) {
	let device_id = build_device_id(info.serial_number());

	// Only skip if the device is registered AND the read thread is still alive
	// (indicated by the device_id remaining in GALLEON_DEVICES). If the thread
	// died and deregister_device ran, GALLEON_DEVICES will no longer contain it
	// and we fall through to re-open and re-spawn.
	if GALLEON_DEVICES.read().await.contains(&device_id) {
		println!("GALLEON: button interface already open for {device_id}");
		return;
	}

	println!("GALLEON: trying to open button interface for {device_id}");

	// Brief pause so that the udev driver_override=none rule has time to
	// detach hid-generic from this interface before we claim it via hidraw.
	std::thread::sleep(std::time::Duration::from_millis(500));

	let device = match info.open_device(api) {
		Ok(device) => {
			println!("GALLEON: opened button interface for {device_id}");
			device
		}
		Err(error) => {
			println!(
				"GALLEON: failed to open button interface for {device_id}: {error}"
			);
			log::warn!(
				"Failed to open Galleon button interface {device_id}: {error}"
			);
			return;
		}
	};

	let name = info
	.product_string()
	.unwrap_or("Corsair Galleon 100 SD")
	.to_owned();

	match register_device(&device_id, name).await {
		Ok(_) => println!("GALLEON: registered {device_id}"),
		Err(error) => {
			println!("GALLEON: failed to register {device_id}: {error}");
			log::warn!("Failed to register Galleon device {device_id}: {error}");
			return;
		}
	}

	GALLEON_DEVICES.write().await.insert(device_id.clone());

	// Capture the Tokio handle NOW, while we are inside an async context.
	// The read loop runs on a plain OS thread with no Tokio runtime, so it
	// cannot call Handle::current() itself — we pass the handle in instead.
	let rt = tokio::runtime::Handle::current();
	std::thread::spawn(move || read_loop(device_id, device, rt));
}

pub async fn initialise_devices() {
	println!("GALLEON: initialise_devices() called");

	let api = match HidApi::new() {
		Ok(api)    => api,
		Err(error) => {
			println!("GALLEON: failed to initialise hidapi: {error}");
			log::warn!("Failed to initialise hidapi for Galleon: {error}");
			return;
		}
	};

	println!("GALLEON: scanning HID devices");

	for info in api.device_list() {
		println!(
			"GALLEON: found HID {:04x}:{:04x} iface={} product={:?} serial={:?}",
		   info.vendor_id(), info.product_id(), info.interface_number(),
				 info.product_string(), info.serial_number()
		);

		if info.vendor_id() != GALLEON_VENDOR_ID {
			continue;
		}

		let pid = info.product_id();
		if pid == GALLEON_DISPLAY_PRODUCT_ID && info.interface_number() == 0 {
			println!(
				"GALLEON: matched display interface (0x{:04x}) iface={} path={:?}",
					 pid, info.interface_number(), info.path()
			);
			// Open for image writes AND open a second handle for button reads.
			open_display_interface(&api, info).await;
			open_button_interface_display(&api, info).await;
		} else if pid == GALLEON_KEYBOARD_PRODUCT_ID && info.interface_number() == 0 {
			println!(
				"GALLEON: skipping keyboard product (0x{:04x}), using display for buttons",
					 pid
			);
		} else if pid == GALLEON_DISPLAY_PRODUCT_ID || pid == GALLEON_KEYBOARD_PRODUCT_ID {
			println!(
				"GALLEON: skipping 0x{:04x} iface={} (not needed)",
					 pid, info.interface_number()
			);
		}
	}

	println!("GALLEON: scan complete");

	// Spawn the right-knob reader once (grabs /dev/input/event16 exclusively).
	static RIGHT_KNOB_SPAWNED: std::sync::atomic::AtomicBool =
	std::sync::atomic::AtomicBool::new(false);
	if !RIGHT_KNOB_SPAWNED.swap(true, std::sync::atomic::Ordering::SeqCst) {
		std::thread::spawn(|| right_knob_loop());
	}
}

// Reads /dev/input/event16 (right knob: volume up/down/mute) exclusively so
// that Tauri/GTK never sees those keycodes. Translates them to pactl commands.
fn find_galleon_consumer_node() -> Option<String> {
	for i in 0..32u32 {
		let name_path = format!("/sys/class/input/event{i}/device/name");
		let Ok(name) = std::fs::read_to_string(&name_path) else { continue };
		if !name.to_uppercase().contains("GALLEON") { continue }
		// Consumer control node has very short key capability (only mute/vol bits)
		// Keyboard node has a very long key bitmap
		let cap_path = format!("/sys/class/input/event{i}/device/capabilities/key");
		let Ok(cap) = std::fs::read_to_string(&cap_path) else { continue };
		let cap = cap.trim();
		println!("GALLEON KNOB: event{i} name={} cap={}", name.trim(), cap);
		// Short bitmap = consumer control; long bitmap = keyboard
		if cap.len() <= 16 {
			println!("GALLEON KNOB: found consumer control at /dev/input/event{i}");
			return Some(format!("/dev/input/event{i}"));
		}
	}
	None
}

fn right_knob_loop() {
	use std::fs::OpenOptions;
	use std::io::Read;
	use std::os::unix::io::AsRawFd;

	// Linux input_event: { timeval (16 bytes), type (u16), code (u16), value (i32) }
	// Total = 24 bytes on 64-bit.
	#[repr(C)]
	#[derive(Default, Copy, Clone)]
	struct InputEvent {
		tv_sec:  i64,
		tv_usec: i64,
		kind:    u16,
		code:    u16,
		value:   i32,
	}

	const EV_KEY:        u16 = 0x01;
	const KEY_MUTE:      u16 = 113;
	const KEY_VOLUMEDOWN:u16 = 114;
	const KEY_VOLUMEUP:  u16 = 115;
	const EVIOCGRAB:     u64 = 0x40044590;

	// Scan all event nodes to find the Galleon consumer control device
	// (the one that sends KEY_VOLUMEUP/DOWN/MUTE). It has a short capability
	// bitmap compared to the keyboard node.
	let detected = find_galleon_consumer_node();
	let path = detected.as_deref().unwrap_or("/dev/input/event16");

	let file = match OpenOptions::new().read(true).open(path) {
		Ok(f) => f,
		Err(e) => {
			println!("GALLEON KNOB: could not open {path}: {e}");
			return;
		}
	};

	// Grab exclusively so GTK/Tauri never sees these events.
	let fd = file.as_raw_fd();
	unsafe {
		let ret = libc::ioctl(fd, EVIOCGRAB, 1u32);
		if ret != 0 {
			println!("GALLEON KNOB: EVIOCGRAB failed ({}), continuing anyway", ret);
		} else {
			println!("GALLEON KNOB: grabbed {path} exclusively");
		}
	}

	println!("GALLEON KNOB: right knob reader started on {path}");

	let event_size = std::mem::size_of::<InputEvent>();
	let mut buf = vec![0u8; event_size];
	let mut file = file;

	loop {
		let n = match file.read(&mut buf) {
			Ok(n) => n,
			Err(e) => { println!("GALLEON KNOB: read error: {e}"); break; }
		};
		if n < event_size { continue; }

		let ev: InputEvent = unsafe { std::ptr::read(buf.as_ptr() as *const _) };

		if ev.kind != EV_KEY || ev.value != 1 { continue; }

		let cmd = match ev.code {
			KEY_VOLUMEUP   => "pactl set-sink-volume @DEFAULT_SINK@ +5%",
			KEY_VOLUMEDOWN => "pactl set-sink-volume @DEFAULT_SINK@ -5%",
			KEY_MUTE       => "pactl set-sink-mute @DEFAULT_SINK@ toggle",
			_ => continue,
		};

		println!("GALLEON KNOB: {cmd}");
		let _ = std::process::Command::new("sh").arg("-c").arg(cmd).status();
	}
}

fn encode_image_to_jpeg(image: &str) -> Result<Vec<u8>, anyhow::Error> {
	let data = image.split_once(',').map(|(_, d)| d).unwrap_or(image);
	let bytes = base64::engine::general_purpose::STANDARD.decode(data)?;

	let img = image::load_from_memory(&bytes)?.resize_exact(
		GALLEON_IMAGE_WIDTH,
		GALLEON_IMAGE_HEIGHT,
		image::imageops::FilterType::Lanczos3,
	);

	let mut jpeg = Vec::new();
	{
		let mut encoder =
		image::codecs::jpeg::JpegEncoder::new_with_quality(&mut jpeg, 90);
		encoder.encode_image(&img)?;
	}
	Ok(jpeg)
}

fn build_image_packet(
	key: u8,
	chunk_index: u16,
	is_final: bool,
	chunk: &[u8],
) -> [u8; GALLEON_HID_PACKET_SIZE] {
	let mut packet = [0u8; GALLEON_HID_PACKET_SIZE];
	packet[0] = 0x02;
	packet[1] = 0x07;
	packet[2] = key;
	packet[3] = if is_final { 0x01 } else { 0x00 };

	let chunk_len = chunk.len() as u16;
	packet[4] = (chunk_len & 0xff) as u8;
	packet[5] = (chunk_len >> 8) as u8;
	packet[6] = (chunk_index & 0xff) as u8;
	packet[7] = (chunk_index >> 8) as u8;

	packet[GALLEON_IMAGE_HEADER_SIZE..GALLEON_IMAGE_HEADER_SIZE + chunk.len()]
	.copy_from_slice(chunk);
	packet
}

// Writes a pre-encoded JPEG to the Galleon display in chunked HID packets.
// All HID writes happen inside one spawn_blocking call so the mutex is held
// for the full transfer — the display rejects interleaved packets from
// concurrent writers.
async fn write_jpeg_to_display(
	device_id: &str,
	key: u8,
	jpeg: &[u8],
) -> Result<(), anyhow::Error> {
	let display = {
		let displays = GALLEON_DISPLAYS.read().await;
		displays.get(device_id).cloned()
	};

	let Some(display) = display else {
		println!("GALLEON IMAGE: no display interface for {device_id}");
		return Ok(());
	};

	println!(
		"GALLEON IMAGE: writing jpeg device={} key={} size={}",
		device_id, key, jpeg.len()
	);

	let jpeg_vec = jpeg.to_vec();

	tokio::task::spawn_blocking(move || -> Result<(), anyhow::Error> {
		let guard = display
		.lock()
		.map_err(|_| anyhow::anyhow!("Galleon display mutex poisoned"))?;

		for (chunk_index, chunk) in jpeg_vec.chunks(GALLEON_IMAGE_CHUNK_SIZE).enumerate() {
			let is_final =
			(chunk_index + 1) * GALLEON_IMAGE_CHUNK_SIZE >= jpeg_vec.len();
			let packet = build_image_packet(key, chunk_index as u16, is_final, chunk);

			println!(
				"GALLEON TX key={} chunk={} final={} first16={:02x?}",
				key, chunk_index, is_final, &packet[..16]
			);

			let written = guard
			.write(&packet)
			.map_err(|e| anyhow::anyhow!(e))?;

			println!(
				"GALLEON IMAGE: wrote key={} chunk={} final={} bytes={}",
				key, chunk_index, is_final, written
			);
		}
		Ok(())
	})
	.await??;

	Ok(())
}

pub async fn update_image(
	context: &crate::shared::Context,
	image: Option<&str>,
) -> Result<(), anyhow::Error> {
	println!(
		"GALLEON IMAGE: update_image key={} image_present={}",
		context.position, image.is_some()
	);

	// Map OpenDeck logical position -> Galleon LCD key index.
	let lcd_key = translate_lcd_key(context.position);

	let jpeg = if let Some(image) = image {
		encode_image_to_jpeg(image)?
	} else {
		// No image assigned — send a solid black frame so the Galleon
		// firmware's built-in overlay doesn't show through.
		let img = image::DynamicImage::new_rgb8(GALLEON_IMAGE_WIDTH, GALLEON_IMAGE_HEIGHT);
		let mut buf = Vec::new();
		image::codecs::jpeg::JpegEncoder::new_with_quality(&mut buf, 90)
		.encode_image(&img)?;
		buf
	};

	println!(
		"GALLEON JPEG OpenDeck key={} LCD key={} size={}",
		context.position, lcd_key, jpeg.len()
	);

	// Cache so the repaint loop can keep the image alive.
	GALLEON_LAST_IMAGES
	.write()
	.await
	.entry(context.device.clone())
	.or_default()
	.insert(lcd_key, jpeg.clone());

	write_jpeg_to_display(&context.device, lcd_key, &jpeg).await?;

	Ok(())
}

pub async fn clear_screen(id: &str) -> Result<(), anyhow::Error> {
	println!("GALLEON IMAGE: clear_screen device={id}");

	// Drop cached images so the repaint loop stops restoring them.
	GALLEON_LAST_IMAGES.write().await.remove(id);

	// Send a black JPEG to every key slot.
	for key in 0..12u8 {
		let img = image::DynamicImage::new_rgb8(
			GALLEON_IMAGE_WIDTH,
			GALLEON_IMAGE_HEIGHT,
		);
		let mut jpeg = Vec::new();
		{
			let mut encoder =
			image::codecs::jpeg::JpegEncoder::new_with_quality(&mut jpeg, 90);
			encoder.encode_image(&img)?;
		}
		write_jpeg_to_display(id, key, &jpeg).await?;
	}

	Ok(())
}

pub async fn set_brightness(_id: &str, _brightness: u8) {}

pub async fn reset_devices() {}
