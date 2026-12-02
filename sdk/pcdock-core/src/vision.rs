//! Сравнение JPEG по средней яркости и цвету ячеек выбранной области.

use jpeg_decoder::{Decoder, PixelFormat};

const COLS: usize = 12;
const ROWS: usize = 12;

#[derive(Clone, Copy, Debug)]
pub struct Region {
    x: f32,
    y: f32,
    width: f32,
    height: f32,
}

impl Default for Region {
    fn default() -> Self {
        Self { x: 0.0, y: 0.07, width: 1.0, height: 0.93 }
    }
}

impl Region {
    pub fn new(x: f32, y: f32, width: f32, height: f32) -> Option<Self> {
        (x >= 0.0 && y >= 0.0 && width > 0.0 && height > 0.0 && x + width <= 1.0 && y + height <= 1.0)
            .then_some(Self { x, y, width, height })
    }
}

pub struct Preview {
    pixels: Vec<u8>,
    width: usize,
    height: usize,
    stride: usize,
}

pub enum Fingerprint {
    Preview(Box<[[u8; 3]; COLS * ROWS]>),
    Bytes(u64),
}

impl Preview {
    pub fn decode(bytes: &[u8]) -> Option<Self> {
        let mut decoder = Decoder::new(bytes);
        decoder.set_max_decoding_buffer_size(8 * 1024 * 1024);
        let (width, height) = decoder.scale(128, 128).ok()?;
        let pixels = decoder.decode().ok()?;
        let stride = match decoder.info()?.pixel_format {
            PixelFormat::L8 => 1,
            PixelFormat::RGB24 => 3,
            _ => return None,
        };
        Some(Self { pixels, width: usize::from(width), height: usize::from(height), stride })
    }

    pub fn fingerprint(&self, region: Region) -> Fingerprint {
        let start = |fraction: f32, size: usize| ((fraction * size as f32).ceil() as usize).min(size - 1);
        let end = |fraction: f32, size: usize, start: usize| {
            (fraction.mul_add(size as f32, 0.0).floor() as usize).clamp(start + 1, size)
        };
        let x0 = start(region.x, self.width);
        let y0 = start(region.y, self.height);
        let x1 = end(region.x + region.width, self.width, x0);
        let y1 = end(region.y + region.height, self.height, y0);
        let mut cells = [[0; 3]; COLS * ROWS];
        for row in 0..ROWS {
            for col in 0..COLS {
                let x = x0 + (x1 - x0) * col / COLS;
                let y = y0 + (y1 - y0) * row / ROWS;
                let right = (x0 + (x1 - x0) * (col + 1) / COLS).max(x + 1);
                let bottom = (y0 + (y1 - y0) * (row + 1) / ROWS).max(y + 1);
                let mut totals = [0usize; 3];
                for y in y..bottom {
                    for x in x..right {
                        let at = (y * self.width + x) * self.stride;
                        for (channel, count) in totals.iter_mut().enumerate() {
                            *count += usize::from(self.pixels[at + channel.min(self.stride - 1)]);
                        }
                    }
                }
                let pixels = (right - x) * (bottom - y);
                cells[row * COLS + col] = totals.map(|value| (value / pixels) as u8);
            }
        }
        Fingerprint::Preview(Box::new(cells))
    }
}

impl Fingerprint {
    pub fn bytes(data: &[u8]) -> Self {
        let mut hash = 0xcbf29ce484222325u64;
        for byte in data {
            hash = (hash ^ u64::from(*byte)).wrapping_mul(0x100000001b3);
        }
        Self::Bytes(hash)
    }

    pub fn from_jpeg(data: &[u8], region: Region) -> Self {
        Preview::decode(data).map_or_else(|| Self::bytes(data), |p| p.fingerprint(region))
    }

    pub fn changed(&self, previous: &Self) -> bool {
        match (self, previous) {
            (Self::Preview(a), Self::Preview(b)) => {
                a.iter().flatten().zip(b.iter().flatten()).any(|(a, b)| a.abs_diff(*b) > 10)
            }
            (Self::Bytes(a), Self::Bytes(b)) => a != b,
            _ => true,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn status_bar_and_pixels_outside_the_region_do_not_count_as_changes() {
        let preview = |pixels| Preview { pixels, width: 48, height: 48, stride: 1 };
        let before = preview(vec![0; 48 * 48]);
        let mut after = preview(vec![0; 48 * 48]);
        after.pixels[..48 * 3].fill(255);
        let default = Region::default();
        assert!(!after.fingerprint(default).changed(&before.fingerprint(default)));
        after.pixels[48 * 26..48 * 34].fill(200);
        assert!(after.fingerprint(default).changed(&before.fingerprint(default)));
        let top_right = Region::new(0.5, 0.1, 0.5, 0.3).unwrap();
        assert!(!after.fingerprint(top_right).changed(&before.fingerprint(top_right)));
    }
}
