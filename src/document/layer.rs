pub use super::pixels::LayerPixels;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BlendMode {
    Normal,
    Multiply,
    Screen,
    Overlay,
    Darken,
    Lighten,
    SoftLight,
    Difference,
    Add,
}

impl BlendMode {
    pub const ALL: [BlendMode; 9] = [
        Self::Normal,
        Self::Multiply,
        Self::Screen,
        Self::Overlay,
        Self::Darken,
        Self::Lighten,
        Self::SoftLight,
        Self::Difference,
        Self::Add,
    ];
    pub fn as_str(self) -> &'static str {
        match self {
            BlendMode::Normal => "Normal",
            BlendMode::Multiply => "Multiply",
            BlendMode::Screen => "Screen",
            BlendMode::Overlay => "Overlay",
            BlendMode::Darken => "Darken",
            BlendMode::Lighten => "Lighten",
            BlendMode::SoftLight => "Soft Light",
            BlendMode::Difference => "Difference",
            BlendMode::Add => "Add",
        }
    }

    #[cfg(test)]
    pub fn dropdown_index(self) -> u32 {
        match self {
            BlendMode::Normal => 0,
            BlendMode::Multiply => 1,
            BlendMode::Screen => 2,
            BlendMode::Overlay => 3,
            BlendMode::Darken => 4,
            BlendMode::Lighten => 5,
            BlendMode::SoftLight => 6,
            BlendMode::Difference => 7,
            BlendMode::Add => 8,
        }
    }

    #[cfg(test)]
    pub fn from_dropdown_index(idx: u32) -> Self {
        match idx {
            1 => BlendMode::Multiply,
            2 => BlendMode::Screen,
            3 => BlendMode::Overlay,
            4 => BlendMode::Darken,
            5 => BlendMode::Lighten,
            6 => BlendMode::SoftLight,
            7 => BlendMode::Difference,
            8 => BlendMode::Add,
            _ => BlendMode::Normal,
        }
    }

    pub fn ora_composite_op(self) -> &'static str {
        match self {
            BlendMode::Normal => "svg:src-over",
            BlendMode::Multiply => "svg:multiply",
            BlendMode::Screen => "svg:screen",
            BlendMode::Overlay => "svg:overlay",
            BlendMode::Darken => "svg:darken",
            BlendMode::Lighten => "svg:lighten",
            BlendMode::SoftLight => "svg:soft-light",
            BlendMode::Difference => "svg:difference",
            BlendMode::Add => "svg:plus",
        }
    }

    pub fn from_ora(s: &str) -> Self {
        match s {
            "svg:multiply" => BlendMode::Multiply,
            "svg:screen" => BlendMode::Screen,
            "svg:overlay" => BlendMode::Overlay,
            "svg:darken" => BlendMode::Darken,
            "svg:lighten" => BlendMode::Lighten,
            "svg:soft-light" => BlendMode::SoftLight,
            "svg:difference" => BlendMode::Difference,
            "svg:plus" => BlendMode::Add,
            _ => BlendMode::Normal,
        }
    }
}

/// Premultiplied RGBA8, `width * height * 4` bytes.
#[derive(Clone)]
pub struct Layer {
    pub width: u32,
    pub height: u32,
    pub pixels: LayerPixels,
    pub name: String,
    pub opacity: f32,
    pub visible: bool,
    pub blend: BlendMode,
    pub alpha_lock: bool,
    pub locked: bool,
}

impl Layer {
    pub fn new(width: u32, height: u32, name: impl Into<String>) -> Self {
        Self {
            width,
            height,
            pixels: LayerPixels::new(width, height),
            name: name.into(),
            opacity: 1.0,
            visible: true,
            blend: BlendMode::Normal,
            alpha_lock: false,
            locked: false,
        }
    }

    pub(super) fn from_premul(
        width: u32,
        height: u32,
        name: impl Into<String>,
        pixels: Vec<u8>,
    ) -> Self {
        let mut layer = Self::new(width, height, name);
        layer.pixels.copy_from_slice(&pixels);
        layer
    }

    pub fn idx(&self, x: u32, y: u32) -> usize {
        ((y * self.width + x) * 4) as usize
    }

    pub fn pixel_premul(&self, x: u32, y: u32) -> [u8; 4] {
        let i = self.idx(x, y);
        [
            self.pixels[i],
            self.pixels[i + 1],
            self.pixels[i + 2],
            self.pixels[i + 3],
        ]
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn t01_blendmode_as_str() {
        assert_eq!(BlendMode::Normal.as_str(), "Normal");
        assert_eq!(BlendMode::Multiply.as_str(), "Multiply");
        assert_eq!(BlendMode::Screen.as_str(), "Screen");
        assert_eq!(BlendMode::Overlay.as_str(), "Overlay");
        assert_eq!(BlendMode::Darken.as_str(), "Darken");
        assert_eq!(BlendMode::Lighten.as_str(), "Lighten");
        assert_eq!(BlendMode::SoftLight.as_str(), "Soft Light");
        assert_eq!(BlendMode::Difference.as_str(), "Difference");
        assert_eq!(BlendMode::Add.as_str(), "Add");
    }

    #[test]
    fn t01_blendmode_dropdown_roundtrip() {
        for (expected_idx, mode) in BlendMode::ALL.into_iter().enumerate() {
            assert_eq!(mode.dropdown_index(), expected_idx as u32);
            assert_eq!(BlendMode::from_dropdown_index(expected_idx as u32), mode);
        }
        assert_eq!(BlendMode::from_dropdown_index(99), BlendMode::Normal);
    }

    #[test]
    fn t01_blendmode_ora_roundtrip() {
        for mode in BlendMode::ALL {
            assert_eq!(BlendMode::from_ora(mode.ora_composite_op()), mode);
        }
        assert_eq!(BlendMode::Normal.ora_composite_op(), "svg:src-over");
        assert_eq!(BlendMode::Multiply.ora_composite_op(), "svg:multiply");
        assert_eq!(BlendMode::Add.ora_composite_op(), "svg:plus");
        assert_eq!(BlendMode::from_ora("unknown"), BlendMode::Normal);
    }

    #[test]
    fn t01_layer_new_initialization() {
        let layer = Layer::new(4, 3, "test_layer");
        assert_eq!(layer.width, 4);
        assert_eq!(layer.height, 3);
        assert_eq!(layer.pixels.len(), 48);
        assert!(layer.pixels.iter().all(|&b| b == 0));
        assert_eq!(layer.name, "test_layer");
        assert_eq!(layer.opacity, 1.0);
        assert!(layer.visible);
        assert_eq!(layer.blend, BlendMode::Normal);
        assert!(!layer.alpha_lock);
        assert!(!layer.locked);
    }

    #[test]
    fn t01_layer_idx_and_pixel_premul() {
        let mut layer = Layer::new(3, 2, "small_layer");
        assert_eq!(layer.idx(0, 0), 0);
        assert_eq!(layer.idx(1, 1), 16);
        assert_eq!(layer.idx(2, 1), 20);
        layer.pixels[16..20].copy_from_slice(&[10, 20, 30, 40]);
        assert_eq!(layer.pixel_premul(0, 0), [0, 0, 0, 0]);
        assert_eq!(layer.pixel_premul(1, 1), [10, 20, 30, 40]);
    }

    #[test]
    fn t01_layer_new_uses_checked_byte_length() {
        let layer = Layer::new(5, 7, "checked");
        assert_eq!(layer.pixels.len(), 5 * 7 * 4);
    }

    #[test]
    #[should_panic(expected = "layer dimensions overflow pixel buffer size")]
    fn t01_layer_new_panics_on_usize_overflow() {
        let _ = Layer::new(u32::MAX, u32::MAX, "overflow");
    }
}
