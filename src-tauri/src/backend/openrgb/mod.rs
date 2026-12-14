//! OpenRGB support: OpenRGB drives the device's LEDs as an E1.31 (sACN) device.
//!
//! OpenRGB sends E1.31 to `127.0.0.1`; [`receiver`] listens there and hands the colours to the
//! coordinator, which forwards them to the device in the OpenRGB lighting mode. [`setup`] adds the
//! matching device to OpenRGB's configuration when the user asks for it.

pub mod e131;
pub mod receiver;
pub mod setup;

/// Universe OpenRGB sends the DS2000's colours on.
pub const UNIVERSE: u16 = 1;

/// Number of LEDs OpenRGB sees: the mute LED, then the deafen LED.
pub const LED_COUNT: usize = 2;
