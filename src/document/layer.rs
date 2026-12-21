use std::ops::{Deref, DerefMut};
use std::sync::Arc;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BlendMode {
    Normal,
    Multiply,
    Add,
}

impl BlendMode {
    pub fn as_str(self) -> &'static str {
        match self {
            BlendMode::Normal => "Normal",
            BlendMode::Multiply => "Multiply",
            BlendMode::Add => "Add",
        }
    }

    #[cfg(test)]
    pub fn dropdown_index(self) -> u32 {
        match self {
            BlendMode::Normal => 0,
            BlendMode::Multiply => 1,
            BlendMode::Add => 2,
        }
    }

    #[cfg(test)]
    pub fn from_dropdown_index(idx: u32) -> Self {
        match idx {
            1 => BlendMode::Multiply,
            2 => BlendMode::Add,
            _ => BlendMode::Normal,
        }
    }

    pub fn ora_composite_op(self) -> &'static str {
        match self {
            BlendMode::Normal => "svg:src-over",
            BlendMode::Multiply => "svg:multiply",
            BlendMode::Add => "svg:plus",
        }
    }

    pub fn from_ora(s: &str) -> Self {
        match s {
            "svg:multiply" => BlendMode::Multiply,
            "svg:plus" => BlendMode::Add,
            _ => BlendMode::Normal,
        }
    }
}

/// Document snapshots and duplicated layers share storage until the first write.
/// Acquire the mutable slice once outside pixel loops to avoid repeated Arc checks.
#[derive(Clone, Default, Debug, PartialEq, Eq)]
pub struct LayerPixels(Arc<Vec<u8>>);

impl From<Vec<u8>> for LayerPixels {
    fn from(bytes: Vec<u8>) -> Self {
        Self(Arc::new(bytes))
    }
}

impl Deref for LayerPixels {
    type Target = [u8];

    fn deref(&self) -> &[u8] {
        self.0.as_slice()
    }
}

impl DerefMut for LayerPixels {
    fn deref_mut(&mut self) -> &mut [u8] {
        Arc::make_mut(&mut self.0).as_mut_slice()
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
}

impl Layer {
    pub fn new(width: u32, height: u32, name: impl Into<String>) -> Self {
        let len = (width as usize)
            .checked_mul(height as usize)
            .and_then(|n| n.checked_mul(4))
            .expect("layer dimensions overflow pixel buffer size");
        Self::from_premul(width, height, name, vec![0; len])
    }

    pub(super) fn from_premul(width: u32, height: u32, name: impl Into<String>, pixels: Vec<u8>) -> Self {
        debug_assert_eq!(pixels.len(), width as usize * height as usize * 4);
        Self {
            width,
            height,
            pixels: pixels.into(),
            name: name.into(),
            opacity: 1.0,
            visible: true,
            blend: BlendMode::Normal,
        }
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
        assert_eq!(BlendMode::Add.as_str(), "Add");
    }

    #[test]
    fn t01_blendmode_dropdown_roundtrip() {
        assert_eq!(BlendMode::Normal.dropdown_index(), 0);
        assert_eq!(BlendMode::from_dropdown_index(0), BlendMode::Normal);
        assert_eq!(BlendMode::Multiply.dropdown_index(), 1);
        assert_eq!(BlendMode::from_dropdown_index(1), BlendMode::Multiply);
        assert_eq!(BlendMode::Add.dropdown_index(), 2);
        assert_eq!(BlendMode::from_dropdown_index(2), BlendMode::Add);
        assert_eq!(BlendMode::from_dropdown_index(99), BlendMode::Normal);
    }

    #[test]
    fn t01_blendmode_ora_roundtrip() {
        assert_eq!(BlendMode::Normal.ora_composite_op(), "svg:src-over");
        assert_eq!(BlendMode::from_ora("svg:src-over"), BlendMode::Normal);
        assert_eq!(BlendMode::Multiply.ora_composite_op(), "svg:multiply");
        assert_eq!(BlendMode::from_ora("svg:multiply"), BlendMode::Multiply);
        assert_eq!(BlendMode::Add.ora_composite_op(), "svg:plus");
        assert_eq!(BlendMode::from_ora("svg:plus"), BlendMode::Add);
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
