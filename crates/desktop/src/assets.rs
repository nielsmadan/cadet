use std::borrow::Cow;

use gpui::{AssetSource, Result, SharedString};

pub const LOGO_PATH: &str = "brand/logo.svg";

const LOGO_SVG: &[u8] = include_bytes!("../../../assets/logo.svg");

pub struct CadetAssets;

impl AssetSource for CadetAssets {
    fn load(&self, path: &str) -> Result<Option<Cow<'static, [u8]>>> {
        if path == LOGO_PATH {
            return Ok(Some(Cow::Borrowed(LOGO_SVG)));
        }
        gpui_kit_assets::AllAssets.load(path)
    }

    fn list(&self, path: &str) -> Result<Vec<SharedString>> {
        gpui_kit_assets::AllAssets.list(path)
    }
}
