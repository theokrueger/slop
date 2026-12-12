use std::fmt;
use std::str::FromStr;

use ratatui::style::Color;
use serde::{Deserialize, Deserializer, Serialize, Serializer};

use crate::config::ThemeConfig;

/// An RGB color serialized as a six-digit hexadecimal string in TOML.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Rgb {
    pub r: u8,
    pub g: u8,
    pub b: u8,
}

impl Rgb {
    pub const fn new(r: u8, g: u8, b: u8) -> Self {
        Self { r, g, b }
    }

    pub const fn to_ratatui(self) -> Color {
        Color::Rgb(self.r, self.g, self.b)
    }
}

impl fmt::Display for Rgb {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "#{:02x}{:02x}{:02x}", self.r, self.g, self.b)
    }
}

impl FromStr for Rgb {
    type Err = String;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        let digits = value
            .strip_prefix('#')
            .ok_or_else(|| "color must start with '#'".to_owned())?;
        if digits.len() != 6 || !digits.bytes().all(|byte| byte.is_ascii_hexdigit()) {
            return Err("color must use the form #rrggbb".to_owned());
        }

        let component = |range| {
            u8::from_str_radix(&digits[range], 16)
                .map_err(|_| "color must use the form #rrggbb".to_owned())
        };
        Ok(Self::new(
            component(0..2)?,
            component(2..4)?,
            component(4..6)?,
        ))
    }
}

impl Serialize for Rgb {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        serializer.serialize_str(&self.to_string())
    }
}

impl<'de> Deserialize<'de> for Rgb {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        let value = String::deserialize(deserializer)?;
        value.parse().map_err(serde::de::Error::custom)
    }
}

/// Runtime ratatui colors derived from the user configuration.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Theme {
    pub fg: Color,
    pub bg: Color,
    pub accent: Color,
    pub cursor: Color,
    pub highlight: Color,
    pub fg_light: Color,
    pub tool_bg: Color,
    pub user_bg: Color,
    pub sys_bg: Color,
    pub err_bg: Color,
}

impl From<&ThemeConfig> for Theme {
    fn from(config: &ThemeConfig) -> Self {
        Self {
            fg: config.fg.to_ratatui(),
            bg: config.bg.to_ratatui(),
            accent: config.accent.to_ratatui(),
            cursor: config.cursor.to_ratatui(),
            highlight: config.highlight.to_ratatui(),
            fg_light: config.fg_light.to_ratatui(),
            tool_bg: config.tool_bg.to_ratatui(),
            user_bg: config.user_bg.to_ratatui(),
            sys_bg: config.sys_bg.to_ratatui(),
            err_bg: config.err_bg.to_ratatui(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rgb_uses_hex_toml_representation() {
        let color: Rgb = toml::from_str::<toml::Value>("color = \"#aa759f\"")
            .unwrap()
            .get("color")
            .cloned()
            .unwrap()
            .try_into()
            .unwrap();
        assert_eq!(color, Rgb::new(0xaa, 0x75, 0x9f));
        assert_eq!(color.to_string(), "#aa759f");
    }

    #[test]
    fn rejects_non_hex_colors() {
        assert!("#12345".parse::<Rgb>().is_err());
        assert!("93a1a1".parse::<Rgb>().is_err());
        assert!("#gg0000".parse::<Rgb>().is_err());
    }
}
