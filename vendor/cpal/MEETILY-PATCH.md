# CPAL 0.15.3 endpoint identity bridge

Source: crates.io cpal 0.15.3, unchanged locked version. Original archive SHA-256:
`873dab07c8f743075e57f524c583985fbaf745602acbe916a01539364369a779`.
The cached source was byte-compared with all 50 archive source files before copying.
Original Apache-2.0 license, Cargo metadata and source are retained.

AUTOREC-2.1 source change: `src/host/wasapi/device.rs`, public read-only
`Device::endpoint_id() -> Result<String, DeviceNameError>`. It calls `IMMDevice::GetId`
on the exact CPAL device and releases the returned allocation with `CoTaskMemFree`
via RAII on success and UTF-16 conversion failure. It neither activates capture nor
changes endpoint state. Meetily reaches this method via public `Device::as_inner`.

Root `[patch.crates-io]` and the CPAL lock entry select this local source. No crate
version or unrelated dependency resolution changes are intended. No private CPAL
layout access or alternate capture backend is used.

AUTOREC-2.2: `InputCallbackInfo::capture_reliable()` exposes a read-only packet timestamp validity flag. WASAPI sets it false for DATA_DISCONTINUITY (0x1) and TIMESTAMP_ERROR (0x4); other backends report false pending verification. All callback-info construction sites initialize the flag. Audio, callbacks and stream errors are unchanged.

AUTOREC V17: `InputCallbackInfo::capture_frame_position()` supplies the
stream-relative first frame from WASAPI `GetBuffer` on a valid packet.
Other backends provide no frame position. Meetily uses frame positions
for continuity and the existing QPC timestamps for time alignment.
For input only, the callback instant is sampled from
`QueryPerformanceCounter` and converted using its cached frequency.
The WASAPI packet timestamp already uses the same counter. The
device-position timestamp from `IAudioClock` can precede the packet
timestamp when used as the callback instant. Playback uses its
existing clock path.
