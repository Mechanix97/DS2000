use serde::{Deserialize, Serialize};

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
pub struct RGBConfig {
    pub brightness: u8,
    /// How fast the animated modes run, higher being faster. Ignored by `Fixed`, but carried on
    /// every frame regardless so the byte always sits at the same offset.
    pub speed: u8,
    pub rgb_mode: RGBMode,
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
pub enum RGBMode {
    Rainbow,
    Fixed {
        led1: LedRgb,
        led2: LedRgb,
    },
    Breathing {
        led1: LedRgb,
        led2: LedRgb,
    },
    /// The LEDs behave as in `Fixed`, lit while they report mute or deafen, in the colours OpenRGB
    /// last sent instead of stored ones. Never sent as such: the coordinator sends it as `Fixed`
    /// with OpenRGB's colours (see [`RGBConfig::with_openrgb_colours`]).
    OpenRgb,
}

/// Three bytes, so it is `Copy`: passing it by value is cheaper than a reference.
#[derive(Serialize, Deserialize, Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct LedRgb {
    pub red: u8,
    pub green: u8,
    pub blue: u8,
}

impl RGBConfig {
    /// What the device is sent: the OpenRGB mode becomes `Fixed` in `openrgb`, the colours OpenRGB
    /// last sent (mute LED first). Every other mode is sent as stored.
    pub fn with_openrgb_colours(&self, openrgb: [LedRgb; 2]) -> RGBConfig {
        let mut config = self.clone();
        if config.rgb_mode == RGBMode::OpenRgb {
            let [led1, led2] = openrgb;
            config.rgb_mode = RGBMode::Fixed { led1, led2 };
        }
        config
    }
}

impl Default for RGBConfig {
    fn default() -> Self {
        Self {
            brightness: 255,
            // The midpoint, which is the speed the firmware ran at before the control existed.
            speed: 128,
            rgb_mode: RGBMode::Rainbow,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const RED: LedRgb = LedRgb {
        red: 255,
        green: 0,
        blue: 0,
    };
    const BLUE: LedRgb = LedRgb {
        red: 0,
        green: 0,
        blue: 255,
    };

    #[test]
    fn openrgb_is_sent_as_fixed_in_openrgb_s_colours() {
        let stored = RGBConfig {
            brightness: 90,
            speed: 7,
            rgb_mode: RGBMode::OpenRgb,
        };
        assert_eq!(
            stored.with_openrgb_colours([RED, BLUE]),
            RGBConfig {
                brightness: 90,
                speed: 7,
                rgb_mode: RGBMode::Fixed {
                    led1: RED,
                    led2: BLUE
                },
            }
        );
    }

    #[test]
    fn other_modes_ignore_openrgb() {
        let stored = RGBConfig {
            brightness: 90,
            speed: 7,
            rgb_mode: RGBMode::Breathing {
                led1: BLUE,
                led2: BLUE,
            },
        };
        assert_eq!(stored.with_openrgb_colours([RED, RED]), stored);
    }
}
