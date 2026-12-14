# Installation recovery

Based on SideStore idevice 3e55c8486b2057e40c1f74aaaa1155c82341cf76.
Install command write: 20s; full status response: 60s; whole install: 240s.
FFI installation service connect: 15s. These are starting values to validate
on real devices, not performance promises. The install deadline is below the
existing Swift caller watchdog. A timeout or incomplete response discards the
service stream; it does not cancel a request already accepted by iOS.
The typed InstallOutcomeUnknown error (107/3) requires checking installed
state before another attempt. No automatic replay. Explicit device rejection
is a distinct OperationFailed (107/1). Only the Install command was changed;
Upgrade/Uninstall use their existing completion code.

Run the transport-free regression tests:
cargo test --locked -p idevice --no-default-features --features ring,installation_proxy --lib install_deadline_tests
The synthetic tests use a duplex stream and do not interact with any device.
Actual iOS installation and Rust/Swift integration still require Apple CI
and on-device validation.
