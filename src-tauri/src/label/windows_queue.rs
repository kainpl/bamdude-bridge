//! Blocking Windows spooler operations. The caller runs each queue off the async executor.
//! Keep dots integral, including on office drivers whose native DPI exceeds the server's.

use image::RgbaImage;
use serde::{Deserialize, Serialize};
use windows::{
    core::{w, HSTRING, PCWSTR},
    Win32::{
        Graphics::{
            Gdi::{
                CreateDCW, DeleteDC, GetDeviceCaps, StretchDIBits, BITMAPINFO, BITMAPINFOHEADER,
                BI_RGB, DIB_RGB_COLORS, HDC, HORZRES, LOGPIXELSX, LOGPIXELSY, PHYSICALHEIGHT,
                PHYSICALWIDTH, RASTERCAPS, RC_STRETCHDIB, SRCCOPY, VERTRES,
            },
            Printing::{
                EnumPrintersW, PRINTER_ENUM_CONNECTIONS, PRINTER_ENUM_LOCAL, PRINTER_INFO_4W,
            },
        },
        Storage::Xps::{AbortDoc, EndDoc, EndPage, StartDocW, StartPage, DOCINFOW},
    },
};

/// Dimensions are in physical printer dots, even when the server renders at 300 dpi.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, Default)]
pub struct Queue {
    pub name: String,
    pub width_px: u32,
    pub height_px: u32,
    pub dpi: u32,
    pub paper_width_px: u32,
    pub paper_height_px: u32,
}

pub fn raster_dpi(dpi: u32) -> Option<u32> {
    match dpi {
        203 => Some(203),
        300 | 600 | 1200 => Some(300),
        _ => None,
    }
}

struct PrinterDc(HDC);

impl Drop for PrinterDc {
    fn drop(&mut self) {
        // SAFETY: this DC came from CreateDCW and is owned only here.
        unsafe {
            let _ = DeleteDC(self.0);
        }
    }
}

impl PrinterDc {
    fn open(name: &str) -> Result<Self, String> {
        if name.is_empty() || name.contains('\0') {
            return Err("Invalid printer name".into());
        }
        let device = HSTRING::from(name);
        // SAFETY: the device name lives through the call. Use the driver's current defaults.
        let dc = unsafe { CreateDCW(PCWSTR::null(), &device, PCWSTR::null(), None) };
        if dc.is_invalid() {
            return Err("Cannot open this Windows printer".into());
        }
        Ok(Self(dc))
    }

    fn properties(&self, name: &str) -> Queue {
        // SAFETY: this object owns the live DC throughout the query.
        let cap = |index| unsafe { GetDeviceCaps(Some(self.0), index).max(0) as u32 };
        let dpi = cap(LOGPIXELSX);
        if dpi != cap(LOGPIXELSY) || cap(RASTERCAPS) & RC_STRETCHDIB == 0 {
            return Queue {
                name: name.into(),
                ..Queue::default()
            };
        }
        Queue {
            name: name.into(),
            width_px: cap(HORZRES),
            height_px: cap(VERTRES),
            paper_width_px: cap(PHYSICALWIDTH),
            paper_height_px: cap(PHYSICALHEIGHT),
            dpi,
        }
    }
}

pub fn inspect(name: &str) -> Result<Queue, String> {
    PrinterDc::open(name).map(|dc| dc.properties(name))
}

pub fn list() -> Result<Vec<Queue>, String> {
    // Level 4 enumerates installed queues even when the remote printer is unreachable.
    let flags = PRINTER_ENUM_LOCAL | PRINTER_ENUM_CONNECTIONS;
    let mut needed = 0;
    let mut count = 0;
    // SAFETY: the first call asks only for the size, with valid output pointers.
    let probe = unsafe { EnumPrintersW(flags, PCWSTR::null(), 4, None, &mut needed, &mut count) };
    if needed == 0 {
        return probe.map(|_| Vec::new()).map_err(|e| e.to_string());
    }

    // Align the buffer for the array of PRINTER_INFO_4W records followed by strings.
    let mut storage = vec![0usize; (needed as usize).div_ceil(size_of::<usize>())];
    // SAFETY: the allocation has at least 'needed' bytes. Windows initializes the records
    // and the NUL-terminated names within the same buffer. Retain it until names are copied.
    let records = unsafe {
        let bytes = std::slice::from_raw_parts_mut(storage.as_mut_ptr().cast(), needed as usize);
        EnumPrintersW(
            flags,
            PCWSTR::null(),
            4,
            Some(bytes),
            &mut needed,
            &mut count,
        )
        .map_err(|e| e.to_string())?;
        std::slice::from_raw_parts(storage.as_ptr().cast::<PRINTER_INFO_4W>(), count as usize)
    };
    let mut queues = Vec::new();
    for record in records {
        if record.pPrinterName.is_null() {
            continue;
        }
        // SAFETY: the name is part of the live enumeration buffer above.
        let name = unsafe { record.pPrinterName.to_string() }.map_err(|e| e.to_string())?;
        let queue = inspect(&name).unwrap_or_else(|_| Queue {
            name,
            ..Queue::default()
        });
        queues.push(queue);
    }
    Ok(queues)
}

struct Layout {
    scale: u32,
    left: u32,
    top: u32,
    width: u32,
    height: u32,
}

impl Layout {
    fn new(queue: &Queue, image: &RgbaImage) -> Result<Self, String> {
        let dpi = raster_dpi(queue.dpi).ok_or("Unsupported printer resolution")?;
        let scale = queue.dpi / dpi;
        let width = image.width().min(queue.width_px / scale);
        let height = image.height().min(queue.height_px / scale);
        let dx = image.width() - width;
        let dy = image.height() - height;

        // A 101 mm raster is 808 dots at 203 dpi. Some nominally 101 mm rolls expose
        // only 800. Office paper also has unprintable margins. A trim is permitted only
        // for a small, entirely blank border, never to squeeze content onto a page.
        let office = queue.paper_width_px.min(queue.paper_height_px) >= queue.dpi * 8;
        let max_edge = (dpi * if office { 50 } else { 10 }).div_ceil(254);
        if width == 0 || height == 0 || dx > 2 * max_edge || dy > 2 * max_edge {
            return Err("The image does not fit the printable area".into());
        }
        let left = dx / 2;
        let top = dy / 2;
        if dx != 0 || dy != 0 {
            for (x, y, p) in image.enumerate_pixels() {
                if (x < left || x >= left + width || y < top || y >= top + height)
                    && p[3] != 0
                    && p.0[..3] != [255; 3]
                {
                    return Err("The printable area would cut off part of the label".into());
                }
            }
        }
        Ok(Self {
            scale,
            left,
            top,
            width,
            height,
        })
    }

    /// Top-down, DWORD-aligned BGRX over white. Repeat each dot ourselves so the
    /// driver gets identical source and destination dimensions, with no interpolation.
    fn band(&self, image: &RgbaImage, first: u32, rows: u32) -> Vec<u8> {
        let mut bits =
            Vec::with_capacity(self.width as usize * (self.scale * rows * self.scale * 4) as usize);
        for y in self.top + first..self.top + first + rows {
            let row = bits.len();
            for x in self.left..self.left + self.width {
                let [r, g, b, a] = image.get_pixel(x, y).0;
                let white = |value: u8| 255 - (((255 - value) as u16 * a as u16 + 127) / 255) as u8;
                let pixel = [white(b), white(g), white(r), 0];
                for _ in 0..self.scale {
                    bits.extend_from_slice(&pixel);
                }
            }
            let end = bits.len();
            for _ in 1..self.scale {
                bits.extend_from_within(row..end);
            }
        }
        bits
    }

    fn draw(&self, dc: HDC, queue: &Queue, image: &RgbaImage) -> Result<(), String> {
        let width = self.width * self.scale;
        let x = (queue.width_px - width) / 2;
        let y = (queue.height_px - self.height * self.scale) / 2;
        // Limit working memory on 1200 dpi office printers to a strip of the page.
        for first in (0..self.height).step_by(64) {
            let rows = (self.height - first).min(64);
            let bits = self.band(image, first, rows);
            let h = (rows * self.scale) as i32;
            let w = width as i32;
            let info = BITMAPINFO {
                bmiHeader: BITMAPINFOHEADER {
                    biSize: size_of::<BITMAPINFOHEADER>() as u32,
                    biWidth: w,
                    biHeight: -h,
                    biPlanes: 1,
                    biBitCount: 32,
                    biCompression: BI_RGB.0,
                    ..Default::default()
                },
                ..Default::default()
            };
            // SAFETY: bits holds exactly w × h four-byte pixels for this synchronous
            // copy. The printer DC remains live until the end of the document.
            let copied = unsafe {
                StretchDIBits(
                    dc,
                    x as i32,
                    (y + first * self.scale) as i32,
                    w,
                    h,
                    0,
                    0,
                    w,
                    h,
                    Some(bits.as_ptr().cast()),
                    &info,
                    DIB_RGB_COLORS,
                    SRCCOPY,
                )
            };
            if copied != h {
                return Err("Windows did not copy the full label to the page".into());
            }
        }
        Ok(())
    }
}

pub fn print(queue: &Queue, image: &RgbaImage, copies: u32) -> Result<(), String> {
    if copies == 0 {
        return Err("At least one copy is required".into());
    }
    let dc = PrinterDc::open(&queue.name)?;
    if dc.properties(&queue.name) != *queue {
        return Err("Printer resolution, paper or printable area changed".into());
    }
    let layout = Layout::new(queue, image)?;
    let doc = DOCINFOW {
        cbSize: size_of::<DOCINFOW>() as i32,
        lpszDocName: w!("BamDude"),
        ..Default::default()
    };
    // SAFETY: this thread owns the DC. No printing begins until all validation passed.
    if unsafe { StartDocW(dc.0, &doc) } <= 0 {
        return Err("Windows could not start the document".into());
    }
    let send = || {
        for _ in 0..copies {
            // SAFETY: one page at a time on our active document.
            if unsafe { StartPage(dc.0) } <= 0 {
                return Err("Windows could not start the page".into());
            }
            layout.draw(dc.0, queue, image)?;
            if unsafe { EndPage(dc.0) } <= 0 {
                return Err("Windows could not finish the page".into());
            }
        }
        if unsafe { EndDoc(dc.0) } <= 0 {
            return Err("Windows could not finish the document".into());
        }
        Ok(())
    };
    let result = send();
    if result.is_err() {
        // SAFETY: StartDocW succeeded and the document was not handed off successfully.
        unsafe {
            AbortDoc(dc.0);
        }
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;
    use image::Rgba;

    fn queue(dpi: u32, width: u32, height: u32) -> Queue {
        Queue {
            name: "Printer".into(),
            dpi,
            width_px: width,
            height_px: height,
            paper_width_px: width,
            paper_height_px: height,
        }
    }

    #[test]
    fn each_dot_becomes_an_exact_square_without_interpolation() {
        for (dpi, source, scale) in [(203, 203, 1), (300, 300, 1), (600, 300, 2), (1200, 300, 4)] {
            assert_eq!(raster_dpi(dpi), Some(source));
            let image = RgbaImage::from_fn(3, 2, |x, y| Rgba([x as u8, y as u8, 50, 255]));
            let layout = Layout::new(&queue(dpi, 800, 800), &image).unwrap();
            let band = layout.band(&image, 0, 2);
            assert_eq!(band.len(), 3 * 2 * scale * scale * 4);
            for (i, &dot) in band.as_chunks::<4>().0.iter().enumerate() {
                let x = i % (3 * scale) / scale;
                let y = i / (3 * scale * scale);
                assert_eq!(dot, [50, y as u8, x as u8, 0]);
            }
        }
        assert_eq!(raster_dpi(0), None);
        assert_eq!(raster_dpi(200), None);
        assert_eq!(raster_dpi(360), None);
    }

    #[test]
    fn only_completely_blank_margins_may_be_trimmed() {
        let printer = queue(203, 800, 800);
        let mut image = RgbaImage::from_pixel(808, 808, Rgba([255; 4]));
        image.put_pixel(4, 4, Rgba([0, 0, 0, 255]));
        let layout = Layout::new(&printer, &image).unwrap();
        assert_eq!(
            (layout.left, layout.top, layout.width, layout.height),
            (4, 4, 800, 800)
        );
        assert_eq!(layout.band(&image, 0, 1)[..4], [0; 4]);
        for (x, y) in [(3, 4), (4, 3), (804, 803), (803, 804)] {
            image.put_pixel(x, y, Rgba([254, 255, 255, 255]));
            assert!(Layout::new(&printer, &image).is_err());
            image.put_pixel(x, y, Rgba([255; 4]));
        }
        assert!(Layout::new(&queue(203, 760, 800), &image).is_err());
    }

    #[test]
    fn office_margins_never_stretch_a_small_label_or_trim_ink() {
        let mut office = queue(600, 4960, 7014);
        office.width_px = 4760;
        office.height_px = 6814;
        let label = RgbaImage::new(1193, 1193);
        let layout = Layout::new(&office, &label).unwrap();
        assert_eq!(layout.width * layout.scale, 2386);
        let mut page = RgbaImage::new(2480, 3507);
        let layout = Layout::new(&office, &page).unwrap();
        assert_eq!((layout.left, layout.top), (50, 50));
        page.put_pixel(49, 50, Rgba([0, 0, 0, 255]));
        assert!(Layout::new(&office, &page).is_err());
    }
}
