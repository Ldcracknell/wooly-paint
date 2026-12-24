use super::pixels::LayerPixels;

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
        Self::ALL
            .into_iter()
            .find(|m| m.ora_composite_op() == s)
            .unwrap_or(Self::Normal)
    }

    pub fn psd_key(self) -> [u8; 4] {
        match self {
            BlendMode::Normal => *b"norm",
            BlendMode::Multiply => *b"mul ",
            BlendMode::Screen => *b"scrn",
            BlendMode::Overlay => *b"over",
            BlendMode::Darken => *b"dark",
            BlendMode::Lighten => *b"lite",
            BlendMode::SoftLight => *b"sLit",
            BlendMode::Difference => *b"diff",
            BlendMode::Add => *b"lddg",
        }
    }

    pub fn from_psd_key(key: [u8; 4]) -> Self {
        Self::ALL
            .into_iter()
            .find(|m| m.psd_key() == key)
            .unwrap_or(Self::Normal)
    }
}

/// Premultiplied RGBA8, `width * height * 4` bytes stored as shared 64×64 tiles.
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
        Self::from_pixels(width, height, name, LayerPixels::new(width, height))
    }

    pub(super) fn from_pixels(
        width: u32,
        height: u32,
        name: impl Into<String>,
        pixels: LayerPixels,
    ) -> Self {
        Self {
            width,
            height,
            pixels,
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
        pixels: &[u8],
    ) -> Self {
        Self::from_pixels(
            width,
            height,
            name,
            LayerPixels::from_dense(width, height, pixels),
        )
    }

    pub fn idx(&self, x: u32, y: u32) -> usize {
        (y as usize * self.width as usize + x as usize) * 4
    }

    pub fn pixel_premul(&self, x: u32, y: u32) -> [u8; 4] {
        let i = self.idx(x, y);
        self.pixels[i..i + 4].try_into().unwrap()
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
    fn t01_blendmode_ora_roundtrip() {
        for mode in BlendMode::ALL {
            assert_eq!(BlendMode::from_ora(mode.ora_composite_op()), mode);
        }
        assert_eq!(BlendMode::Normal.ora_composite_op(), "svg:src-over");
        assert_eq!(BlendMode::Multiply.ora_composite_op(), "svg:multiply");
        assert_eq!(BlendMode::Add.ora_composite_op(), "svg:plus");
        assert_eq!(BlendMode::from_ora("unknown"), BlendMode::Normal);
        assert_eq!(BlendMode::from_ora("svg:src-over"), BlendMode::Normal);
    }

    #[test]
    fn t01_layer_new_initialization() {
        let layer = Layer::new(4, 3, "test_layer");
        assert_eq!(layer.width, 4);
        assert_eq!(layer.height, 3);
        assert_eq!(layer.pixels.len(), 48);
        assert!(layer.pixels.is_all_clear());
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
    fn t01_layer_from_premul_roundtrip() {
        let dense = vec![7u8; 5 * 7 * 4];
        let from_dense = Layer::from_premul(5, 7, "dense", &dense);
        assert_eq!((from_dense.width, from_dense.height), (5, 7));
        assert_eq!(from_dense.pixels.len(), 5 * 7 * 4);
        assert_eq!(from_dense.pixel_premul(4, 6), [7, 7, 7, 7]);
        let mut raw = vec![0u8; dense.len()];
        from_dense.pixels.read_into(0, &mut raw);
        assert_eq!(raw, dense);
    }

    #[test]
    fn t01_layer_idx_uses_usize_arithmetic() {
        let layer = Layer::new(65_536, 16_385, "wide");
        assert_eq!(layer.idx(0, 0), 0);
        assert_eq!(
            layer.idx(65_535, 16_384),
            (16_384usize * 65_536 + 65_535) * 4
        );
    }

    #[test]
    #[should_panic(expected = "layer dimensions overflow pixel buffer size")]
    fn t01_layer_new_panics_on_usize_overflow() {
        let _ = Layer::new(u32::MAX, u32::MAX, "overflow");
    }
}
