//! A setting that is off, on, or on while something on screen asks for it (`[[output]] vrr` and
//! `hdr`).

use serde::de::{self, Deserializer};
use serde::Deserialize;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Demand {
    #[default]
    Off,
    On,
    OnDemand,
}

impl Demand {
    pub fn name(self) -> &'static str {
        match self {
            Demand::Off => "off",
            Demand::On => "on",
            Demand::OnDemand => "on-demand",
        }
    }
}

impl<'de> Deserialize<'de> for Demand {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        #[derive(Deserialize)]
        #[serde(untagged)]
        enum Raw {
            Bool(bool),
            Text(String),
        }
        Ok(match Raw::deserialize(d)? {
            Raw::Bool(true) => Demand::On,
            Raw::Bool(false) => Demand::Off,
            Raw::Text(text) => match text.as_str() {
                "on" => Demand::On,
                "off" => Demand::Off,
                "on-demand" => Demand::OnDemand,
                other => return Err(de::Error::custom(format!("it's true, false, \"on\", \"off\" or \"on-demand\", not `{other}`"))),
            },
        })
    }
}
