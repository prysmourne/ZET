use serde::{Deserialize, Deserializer, Serialize, de};
use std::fmt;

#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd, Serialize, Deserialize)]
pub struct Dimensions {
    pub width: u32,
    pub height: u32,
}

impl Dimensions {
    pub const HD: Self = Self {
        width: 1280,
        height: 720,
    };
    pub const FULL_HD: Self = Self {
        width: 1920,
        height: 1080,
    };

    pub fn validate(self) -> Result<(), &'static str> {
        if self.width < 2 || self.height < 2 {
            Err("The video size must be at least 2 × 2 pixels.")
        } else {
            Ok(())
        }
    }
}

impl fmt::Display for Dimensions {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{} × {}", self.width, self.height)
    }
}

/// A request on the wire always has concrete client pixels or asks for the source.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum StreamSize {
    Host,
    Fit(Dimensions),
}

impl StreamSize {
    pub fn limit(self) -> Option<Dimensions> {
        match self {
            Self::Host => None,
            Self::Fit(size) => Some(size),
        }
    }

    /// Scale a fitted size by a percentage, rounded to even pixels.
    #[cfg(any(target_os = "macos", test))]
    pub fn scaled(self, percent: u8) -> Self {
        let scale = |n: u32| {
            let even = (u64::from(n) * u64::from(percent) + 100) / 200 * 2;
            even.clamp(2, u64::from(u32::MAX - 1)) as u32
        };
        match self {
            Self::Host => Self::Host,
            Self::Fit(size) => Self::Fit(Dimensions {
                width: scale(size.width),
                height: scale(size.height),
            }),
        }
    }
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum Resolution {
    #[default]
    Client,
    Host,
    Fixed(Dimensions),
}

impl Resolution {
    pub fn request(self, monitor: Option<Dimensions>) -> Result<StreamSize, &'static str> {
        match self {
            Self::Client => monitor.map(StreamSize::Fit).ok_or(
                "The client display size is unavailable. Choose Host or a resolution in Settings.",
            ),
            Self::Host => Ok(StreamSize::Host),
            Self::Fixed(size) => Ok(StreamSize::Fit(size)),
        }
    }

    pub fn read_preference<'de, D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        #[derive(Deserialize)]
        #[serde(untagged)]
        enum Stored {
            Current(Resolution),
            Legacy(u16),
        }
        match Stored::deserialize(d)? {
            Stored::Current(choice) => Ok(choice),
            Stored::Legacy(720) => Ok(Self::Fixed(Dimensions::HD)),
            Stored::Legacy(1080) => Ok(Self::Fixed(Dimensions::FULL_HD)),
            Stored::Legacy(_) => Err(de::Error::custom("Unknown legacy video size")),
        }
    }
}

impl fmt::Display for Resolution {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Client => f.write_str("Client"),
            Self::Host => f.write_str("Host"),
            Self::Fixed(size) => size.fmt(f),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn render_scale_rounds_to_even_pixels_and_keeps_host_size() {
        let fit = |width, height| StreamSize::Fit(Dimensions { width, height });
        assert_eq!(fit(2560, 1440).scaled(67), fit(1716, 964));
        assert_eq!(fit(1920, 1080).scaled(75), fit(1440, 810));
        assert_eq!(fit(1921, 1081).scaled(100), fit(1922, 1082));
        assert_eq!(fit(2, 3).scaled(50), fit(2, 2));
        assert_eq!(fit(u32::MAX, 2).scaled(100), fit(u32::MAX - 1, 2));
        assert_eq!(StreamSize::Host.scaled(50), StreamSize::Host);
    }
}
