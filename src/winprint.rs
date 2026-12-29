//! Printer yang terpasang di Windows (USB, dibagikan, PDF): kemampuan, status, dan cetak lewat drivernya (GDI).
use crate::{
    doc::MAX_PX,
    ipp::{Caps, Media, Ticket},
    lang::{tf, tr},
    raster::luma,
};
use image::RgbImage;
use std::{cell::Cell, path::Path};
use windows::{
    core::{Error, HRESULT, HSTRING, PCWSTR, PWSTR},
    Win32::{
        Graphics::{Gdi::*, Printing::*},
        Storage::Xps::*,
    },
};

type Res<T> = Result<T, String>;

/// Awalan alamat yang menandai printer Windows; tanpa ini alamatnya IP.
pub const PREFIX: &str = "windows:";

/// Ukuran baku Windows dan nama PWG-nya, supaya kertas tersimpan dan preset berlaku di kedua jalur.
const PAPERS: [(u16, &str); 14] = [
    (1, "na_letter_8.5x11in"),
    (5, "na_legal_8.5x14in"),
    (7, "na_executive_7.25x10.5in"),
    (9, "iso_a4_210x297mm"),
    (11, "iso_a5_148x210mm"),
    (13, "jis_b5_182x257mm"),
    (20, "na_number-10_4.125x9.5in"),
    (27, "iso_dl_110x220mm"),
    (31, "iso_c6_114x162mm"),
    (34, "iso_b5_176x250mm"),
    (43, "jpn_hagaki_100x148mm"),
    (70, "iso_a6_105x148mm"),
    (73, "jpn_chou3_120x235mm"),
    (74, "jpn_chou4_90x205mm"),
];

struct Handle(PRINTER_HANDLE);
impl Drop for Handle {
    fn drop(&mut self) {
        let _ = unsafe { ClosePrinter(self.0) };
    }
}

fn open(name: &str) -> Res<Handle> {
    let mut h = PRINTER_HANDLE::default();
    unsafe { OpenPrinterW(&HSTRING::from(name), &mut h, None) }.map_err(|e| tf!("Windows can't open the printer {name}. Check that it is still installed. ({})", "Windows tidak bisa membuka printer {name}. Pastikan masih terpasang. ({})"; e.message()))?;
    Ok(Handle(h))
}

/// Pola Windows: tanya besarnya dulu, lalu isi. u64 supaya struktur di dalamnya sejajar.
/// Isinya bisa bertambah di antara keduanya, jadi diulang dengan ukuran yang baru.
fn fetch(call: impl Fn(Option<&mut [u8]>, &mut u32) -> bool) -> Option<Vec<u64>> {
    let mut need = 0;
    call(None, &mut need);
    if need == 0 {
        return None;
    }
    for _ in 0..5 {
        let size = need as usize;
        let mut b = vec![0u64; size.div_ceil(8)];
        let bytes = unsafe { std::slice::from_raw_parts_mut(b.as_mut_ptr().cast(), size) };
        if call(Some(bytes), &mut need) {
            return Some(b);
        }
        if need as usize <= size {
            break;
        }
    }
    None
}

/// Semua printer di Windows: (nama, alamat).
pub fn list() -> Vec<(String, String)> {
    let n = Cell::new(0);
    let get = |b: Option<&mut [u8]>, need: &mut u32| {
        let mut count = 0;
        let ok = unsafe { EnumPrintersW(PRINTER_ENUM_LOCAL | PRINTER_ENUM_CONNECTIONS, PCWSTR::null(), 4, b, need, &mut count) }.is_ok();
        n.set(count as usize);
        ok
    };
    let Some(b) = fetch(get) else { return vec![] };
    let all = unsafe { std::slice::from_raw_parts(b.as_ptr().cast::<PRINTER_INFO_4W>(), n.get()) };
    all.iter().filter_map(|p| unsafe { p.pPrinterName.to_string() }.ok()).map(|n| (n.clone(), format!("{PREFIX}{n}"))).collect()
}

/// Bendera PRINTER_STATUS_* dan apakah Windows menandainya offline.
fn status(name: &str) -> Res<(u32, bool)> {
    let h = open(name)?;
    let b = fetch(|b, need| unsafe { GetPrinterW(h.0, 2, b, need) }.is_ok()).ok_or_else(|| tr("Windows can't read this printer's status.", "Windows tidak bisa membaca status printer ini."))?;
    let i = unsafe { &*b.as_ptr().cast::<PRINTER_INFO_2W>() };
    Ok((i.Status, i.Attributes & PRINTER_ATTRIBUTE_WORK_OFFLINE != 0 || i.Status & PRINTER_STATUS_OFFLINE != 0))
}

/// Masalah printer dengan nama yang sama seperti `printer-state-reasons` di IPP.
pub fn reasons(name: &str) -> Option<Vec<String>> {
    let (s, _) = status(name).ok()?;
    let names = [(PRINTER_STATUS_PAPER_OUT, "media-empty"), (PRINTER_STATUS_PAPER_JAM, "media-jam"), (PRINTER_STATUS_DOOR_OPEN, "door-open"), (PRINTER_STATUS_NO_TONER, "marker-supply-empty")];
    Some(names.into_iter().filter(|n| s & n.0 != 0).map(|n| n.1.to_string()).collect())
}

fn ask(name: &str, what: PRINTER_DEVICE_CAPABILITIES) -> i32 {
    unsafe { DeviceCapabilitiesW(&HSTRING::from(name), PCWSTR::null(), what, None, None) }
}

/// Daftar dari driver, `each` satuan T per isi.
fn ask_list<T: Copy + Default>(name: &str, what: PRINTER_DEVICE_CAPABILITIES, each: usize) -> Vec<T> {
    let n = ask(name, what).max(0) as usize;
    // satu isi cadangan: ada driver yang menjawab lebih banyak pada panggilan kedua
    let mut v = vec![T::default(); (n + 1) * each];
    let got = if n == 0 { 0 } else { unsafe { DeviceCapabilitiesW(&HSTRING::from(name), PCWSTR::null(), what, Some(PWSTR(v.as_mut_ptr().cast())), None) } };
    v.truncate((got.max(0) as usize).min(n) * each);
    v
}

fn texts(name: &str, what: PRINTER_DEVICE_CAPABILITIES, each: usize) -> Vec<String> {
    let clean = |c: &[u16]| String::from_utf16_lossy(c.split(|x| *x == 0).next().unwrap_or(&[])).replace(char::is_control, " ").trim().to_string();
    ask_list::<u16>(name, what, each).chunks_exact(each).map(clean).collect()
}

fn media(id: u16, name: &str, (w, h): (i32, i32)) -> Option<Media> {
    if let Some(p) = PAPERS.iter().find(|p| p.0 == id) {
        return Media::known(p.1);
    }
    (w > 0 && h > 0).then(|| Media::windows(name, w as f32 / 10.0, h as f32 / 10.0))
}

/// Kertas yang dikenal driver, dengan nomornya.
fn papers(name: &str) -> Vec<(u16, Media)> {
    let ids = ask_list::<u16>(name, DC_PAPERS, 1);
    let sizes = ask_list::<i32>(name, DC_PAPERSIZE, 2);
    let names = texts(name, DC_PAPERNAMES, 64);
    let all = ids.into_iter().zip(names).zip(sizes.chunks_exact(2));
    all.filter_map(|((id, n), s)| Some((id, media(id, &n, (s[0], s[1]))?))).collect()
}

/// Jenis kertas dengan nomornya; "stationery" = bawaan driver.
fn types(name: &str) -> Vec<(u32, String)> {
    let known = |(id, n)| match id {
        DMMEDIA_STANDARD => (id, "stationery".into()),
        DMMEDIA_GLOSSY => (id, "photographic-glossy".into()),
        _ => (id, n),
    };
    ask_list::<u32>(name, DC_MEDIATYPES, 1).into_iter().zip(texts(name, DC_MEDIATYPENAMES, 64)).map(known).collect()
}

/// Batas ukuran khusus dalam mm, kalau drivernya menerima.
fn custom(name: &str) -> Option<(f32, f32, f32, f32)> {
    let both = (DM_PAPERLENGTH.0 | DM_PAPERWIDTH.0) as i32;
    if ask(name, DC_FIELDS) & both != both {
        return None;
    }
    let size = |what| Some(ask(name, what)).filter(|v| *v != -1 && *v != 0).map(|v| ((v as u32 & 0xffff) as f32 / 10.0, (v as u32 >> 16) as f32 / 10.0));
    let (lo, hi) = (size(DC_MINEXTENT)?, size(DC_MAXEXTENT)?);
    (hi.0 > lo.0 && hi.1 > lo.1).then_some((lo.0, lo.1, hi.0, hi.1))
}

pub fn caps(name: &str) -> Res<Caps> {
    let (_, offline) = status(name)?;
    let media: Vec<Media> = papers(name).into_iter().map(|p| p.1).collect();
    if media.is_empty() {
        return Err(tr("This printer's Windows driver doesn't list any paper sizes.", "Driver Windows printer ini tidak menyebutkan ukuran kertas.").into());
    }
    let h = open(name)?;
    let dm = setup(&h, name, |_| {})?;
    // shortcut: tepi diambil dari kertas bawaan driver, tanya per kertas kalau ada printer yang tepinya berbeda
    let dc = Dc::new(name, &dm, true)?;
    let mut types: Vec<String> = types(name).into_iter().map(|t| t.1).filter(|t| t != "stationery").collect();
    types.insert(0, "stationery".into());
    Ok(Caps {
        name: name.into(),
        id: format!("{PREFIX}{name}"),
        margins: dc.margins(),
        types,
        // hanya pengisi: ketajamannya mengikuti driver saat mencetak, lihat Doc::dpi
        dpis: vec![600],
        gray: true,
        custom: custom(name),
        media,
        offline,
        inks: vec![],
    })
}

/// Setelan driver: bawaan pengguna, diubah, lalu dirapikan driver.
fn setup(h: &Handle, name: &str, change: impl FnOnce(&mut DEVMODEW)) -> Res<Vec<u64>> {
    let bad = || tr("The printer's Windows driver isn't responding. Try reinstalling the printer.", "Driver Windows printer ini tidak menjawab. Coba pasang ulang printernya.").to_string();
    let name = HSTRING::from(name);
    let size = unsafe { DocumentPropertiesW(None, h.0, &name, None, None, 0) };
    if size < size_of::<DEVMODEW>() as i32 {
        return Err(bad());
    }
    let mut b = vec![0u64; (size as usize).div_ceil(8)];
    let p = b.as_mut_ptr().cast::<DEVMODEW>();
    unsafe {
        if DocumentPropertiesW(None, h.0, &name, Some(p), None, DM_OUT_BUFFER.0) < 0 {
            return Err(bad());
        }
        change(&mut *p);
        if DocumentPropertiesW(None, h.0, &name, Some(p), Some(p), (DM_IN_BUFFER | DM_OUT_BUFFER).0) < 0 {
            return Err(bad());
        }
    }
    Ok(b)
}

struct Dc(HDC);
impl Drop for Dc {
    fn drop(&mut self) {
        let _ = unsafe { DeleteDC(self.0) };
    }
}

impl Dc {
    /// `info` = hanya untuk bertanya, tidak bisa mencetak
    fn new(name: &str, dm: &[u64], info: bool) -> Res<Self> {
        let (n, dm) = (HSTRING::from(name), Some(dm.as_ptr().cast::<DEVMODEW>()));
        let dc = unsafe { if info { CreateICW(PCWSTR::null(), &n, PCWSTR::null(), dm) } else { CreateDCW(PCWSTR::null(), &n, PCWSTR::null(), dm) } };
        if dc.is_invalid() {
            return Err(tf!("Windows can't start printing on {name}. Check the printer in Windows Settings.", "Windows tidak bisa mulai mencetak di {name}. Cek printernya di Setelan Windows."));
        }
        Ok(Dc(dc))
    }

    fn get(&self, i: GET_DEVICE_CAPS_INDEX) -> i32 {
        unsafe { GetDeviceCaps(Some(self.0), i) }
    }

    /// Lebar dan tinggi kertas, lalu titik per inci mendatar dan tegak
    fn paper(&self) -> [i32; 4] {
        [self.get(PHYSICALWIDTH), self.get(PHYSICALHEIGHT), self.get(LOGPIXELSX).max(1), self.get(LOGPIXELSY).max(1)]
    }

    /// Atas, kanan, bawah, kiri (mm)
    fn margins(&self) -> [f32; 4] {
        let [w, h, dx, dy] = self.paper();
        let (l, t) = (self.get(PHYSICALOFFSETX), self.get(PHYSICALOFFSETY));
        let mm = |v: i32, dpi: i32| v.max(0) as f32 * 25.4 / dpi as f32;
        [mm(t, dy), mm(w - l - self.get(HORZRES), dx), mm(h - t - self.get(VERTRES), dy), mm(l, dx)]
    }
}

/// Dokumen yang sedang dikirim; dibuang sebelum `finish` = dibatalkan.
pub struct Doc {
    dc: Dc,
    job: Option<Job>,
}

pub struct Job {
    h: Handle,
    id: u32,
}

#[derive(Debug, PartialEq)]
pub enum State {
    Busy,
    /// Perlu tindakan pengguna
    Stuck,
    Done,
    Deleted,
}

fn failed() -> String {
    tf!("Windows couldn't print this page. ({})", "Windows gagal mencetak halaman ini. ({})"; Error::from_thread().message())
}

impl Doc {
    /// `to` = berkas tujuan untuk printer seperti Microsoft Print to PDF; None = Windows yang bertanya.
    /// Ok(None) = pengguna menutup pertanyaan itu.
    pub fn start(name: &str, t: &Ticket, to: Option<&Path>) -> Res<Option<Doc>> {
        let h = open(name)?;
        let paper = papers(name).into_iter().find(|p| p.1.key == t.media.key).map(|p| p.0);
        if paper.is_none() && !t.media.is_custom() {
            return Err(tr("This printer doesn't support that paper.", "Printer ini tidak mendukung kertas tersebut.").into());
        }
        let want = t.kind.unwrap_or("stationery");
        let kind = types(name).into_iter().find(|k| k.1 == want).map(|k| k.0);
        let dm = setup(&h, name, |d| {
            let has = d.dmFields.0;
            // nama formulir dan ukuran lama bisa mengalahkan kertas yang dipilih
            let mut f = has & !(DM_FORMNAME | DM_PAPERLENGTH | DM_PAPERWIDTH | DM_YRESOLUTION).0;
            f |= (DM_ORIENTATION | DM_PAPERSIZE | DM_COPIES | DM_COLOR | DM_PRINTQUALITY).0;
            let p = unsafe { &mut d.Anonymous1.Anonymous1 };
            p.dmOrientation = DMORIENT_PORTRAIT as i16;
            p.dmPaperSize = paper.unwrap_or(DMPAPER_USER as u16) as i16;
            if paper.is_none() {
                p.dmPaperWidth = (t.media.w * 10.0).round() as i16;
                p.dmPaperLength = (t.media.h * 10.0).round() as i16;
                f |= (DM_PAPERLENGTH | DM_PAPERWIDTH).0;
            }
            // salinan, skala, bolak-balik, dan susunan halaman sudah diatur FitPrint sendiri
            p.dmCopies = 1;
            p.dmScale = 100;
            p.dmPrintQuality = match t.quality {
                3 => DMRES_DRAFT,
                5 => DMRES_HIGH,
                _ => DMRES_MEDIUM,
            } as i16;
            d.dmDuplex = DMDUP_SIMPLEX;
            if has & DM_NUP.0 != 0 {
                d.Anonymous2.dmNup = DMNUP_SYSTEM;
            }
            d.dmColor = if t.gray { DMCOLOR_MONOCHROME } else { DMCOLOR_COLOR };
            if let Some(k) = kind {
                d.dmMediaType = k;
                f |= DM_MEDIATYPE.0;
            }
            d.dmFields = DEVMODE_FIELD_FLAGS(f);
        })?;
        let dc = Dc::new(name, &dm, false)?;
        // driver boleh diam-diam mengganti ukuran kertas
        let [w, h_, dx, dy] = dc.paper();
        let off = |px: i32, dpi: i32, mm: f32| (px as f32 * 25.4 / dpi as f32 - mm).abs() > 2.0;
        if off(w, dx, t.media.w) || off(h_, dy, t.media.h) {
            return Err(tr("The printer rejected these settings. Try another paper size or type.", "Printer menolak pengaturan ini. Coba ukuran atau jenis kertas lain.").into());
        }
        let (title, to) = (HSTRING::from(t.name), to.map(|p| HSTRING::from(p)));
        let info = DOCINFOW { cbSize: size_of::<DOCINFOW>() as i32, lpszDocName: PCWSTR(title.as_ptr()), lpszOutput: to.as_ref().map_or(PCWSTR::null(), |t| PCWSTR(t.as_ptr())), ..Default::default() };
        let id = unsafe { StartDocW(dc.0, &info) };
        if id <= 0 {
            const CANCELLED: HRESULT = HRESULT::from_components(1, 7, 1223);
            return if Error::from_thread().code() == CANCELLED { Ok(None) } else { Err(failed()) };
        }
        unsafe { SetStretchBltMode(dc.0, HALFTONE) };
        Ok(Some(Doc { dc, job: Some(Job { h, id: id as u32 }) }))
    }

    /// Titik per inci menurut driver pada kualitas yang dipilih.
    pub fn dpi(&self) -> u32 {
        let [w, h, dx, dy] = self.dc.paper();
        sharpness(w as f64 / dx as f64, h as f64 / dy as f64, dx)
    }

    /// Satu sisi kertas penuh, termasuk tepi yang tidak tercetak.
    pub fn page(&self, img: &RgbImage, dpi: u32, gray: bool) -> Res<()> {
        /// Dikirim per pita: banyak driver gagal pada gambar besar, dan pita putih bisa dilewati
        const BAND: u32 = 128;
        let dc = &self.dc;
        let ok = |r: i32| if r > 0 { Ok(()) } else { Err(failed()) };
        let (w, h) = img.dimensions();
        let [_, _, dx, dy] = dc.paper();
        let at = |v: u32, dev: i32| (v as f64 * dev as f64 / dpi as f64).round() as i32;
        let (left, top, high) = (dc.get(PHYSICALOFFSETX), dc.get(PHYSICALOFFSETY), dc.get(VERTRES));
        let (line, stride) = (w as usize * 3, (w as usize * 3).next_multiple_of(4));
        ok(unsafe { StartPage(dc.0) })?;
        for y in (0..h).step_by(BAND as usize) {
            let n = BAND.min(h - y);
            let (y0, y1) = (at(y, dy) - top, at(y + n, dy) - top);
            let src = &img.as_raw()[y as usize * line..(y + n) as usize * line];
            if y1 <= 0 || y0 >= high || y1 == y0 || src.iter().all(|v| *v == 255) {
                continue;
            }
            // DIB disimpan dari baris terbawah, biru dulu
            let mut bits = vec![0u8; stride * n as usize];
            for (to, from) in bits.chunks_exact_mut(stride).zip(src.chunks_exact(line).rev()) {
                for (t, f) in to.chunks_exact_mut(3).zip(from.chunks_exact(3)) {
                    t.copy_from_slice(&if gray { [luma(f); 3] } else { [f[2], f[1], f[0]] });
                }
            }
            let info = BITMAPINFO { bmiHeader: BITMAPINFOHEADER { biSize: size_of::<BITMAPINFOHEADER>() as u32, biWidth: w as i32, biHeight: n as i32, biPlanes: 1, biBitCount: 24, ..Default::default() }, ..Default::default() };
            ok(unsafe { StretchDIBits(dc.0, -left, y0, at(w, dx), y1 - y0, 0, 0, w as i32, n as i32, Some(bits.as_ptr().cast()), &info, DIB_RGB_COLORS, SRCCOPY) })?;
        }
        ok(unsafe { EndPage(dc.0) })
    }

    pub fn finish(mut self) -> Res<Job> {
        if unsafe { EndDoc(self.dc.0) } <= 0 {
            return Err(failed());
        }
        Ok(self.job.take().unwrap())
    }
}

/// Ketajaman untuk kertas sebesar ini (inci): 600 dpi, atau kurang kalau gambarnya akan melewati batas perender.
fn sharpness(w: f64, h: f64, device: i32) -> u32 {
    // sedikit di bawah batas, karena lebar dan tinggi dibulatkan ke titik terdekat
    let most = (MAX_PX as f64 * 0.998 / (w * h)).sqrt() as u32;
    (device.max(1) as u32).min(600).min(most.max(1))
}

impl Drop for Doc {
    fn drop(&mut self) {
        if self.job.is_some() {
            unsafe { AbortDoc(self.dc.0) };
        }
    }
}

impl Job {
    /// Cetakan yang sudah hilang dari antrean dianggap selesai.
    pub fn state(&self) -> Res<State> {
        let Some(b) = fetch(|b, need| unsafe { GetJobW(self.h.0, self.id, 1, b, need) }.as_bool()) else {
            let e = Error::from_thread();
            const GONE: HRESULT = HRESULT::from_components(1, 7, 87);
            return if e.code() == GONE { Ok(State::Done) } else { Err(tf!("Windows lost track of the print. Check which pages came out before printing again. ({})", "Windows kehilangan jejak cetakannya. Cek kertas yang sudah keluar sebelum mencetak ulang. ({})"; e.message())) };
        };
        Ok(state(unsafe { &*b.as_ptr().cast::<JOB_INFO_1W>() }.Status))
    }

    pub fn cancel(&self) -> bool {
        unsafe { SetJobW(self.h.0, self.id, 0, None, JOB_CONTROL_DELETE) }.as_bool()
    }
}

fn state(s: u32) -> State {
    if s & (JOB_STATUS_DELETED | JOB_STATUS_DELETING) != 0 {
        State::Deleted
    } else if s & (JOB_STATUS_PRINTED | JOB_STATUS_COMPLETE) != 0 {
        State::Done
    } else if s & (JOB_STATUS_ERROR | JOB_STATUS_OFFLINE | JOB_STATUS_PAPEROUT | JOB_STATUS_USER_INTERVENTION | JOB_STATUS_BLOCKED_DEVQ | JOB_STATUS_PAUSED) != 0 {
        State::Stuck
    } else {
        State::Busy
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn status_cetakan() {
        assert_eq!(state(0), State::Busy);
        assert_eq!(state(JOB_STATUS_PRINTING | JOB_STATUS_PAPEROUT), State::Stuck);
        assert_eq!(state(JOB_STATUS_RETAINED | JOB_STATUS_PRINTED), State::Done);
        assert_eq!(state(JOB_STATUS_ERROR | JOB_STATUS_DELETING), State::Deleted);
    }

    #[test]
    fn kertas_besar_tetap_bisa_dirender() {
        let px = |mm: f64, dpi: u32| (mm / 25.4 * dpi as f64).round() as u64;
        for (w, h) in [(210.0, 297.0), (431.8, 558.8), (420.0, 594.0), (841.0, 1189.0), (2000.0, 2000.0)] {
            let d = sharpness(w / 25.4, h / 25.4, 1200);
            assert!(px(w, d) * px(h, d) <= MAX_PX && d >= 100, "{w}x{h}: {d}");
        }
        assert_eq!((sharpness(8.27, 11.69, 600), sharpness(8.27, 11.69, 300)), (600, 300));
    }

    #[test]
    fn ukuran_bertambah_di_tengah_jalan() {
        // butuh 8 byte saat ditanya, 24 saat diisi
        let b = fetch(|b, need| {
            *need = if b.is_none() { 8 } else { 24 };
            b.is_some_and(|b| b.len() >= 24)
        });
        assert_eq!(b.map(|b| b.len()), Some(3));
        // gagal karena sebab lain tidak diulang terus
        let tries = Cell::new(0);
        assert!(fetch(|_, need| { tries.set(tries.get() + 1); *need = 8; false }).is_none() && tries.get() == 2);
    }

    #[test]
    fn nama_kertas() {
        assert_eq!(media(9, "A4", (2100, 2970)).unwrap().key, "iso_a4_210x297mm");
        assert!(PAPERS.iter().all(|p| Media::known(p.1).is_some_and(|m| m.label() != p.1.rsplit_once('_').unwrap().0)));
        let m = media(300, "Folio_F4 (borderless)", (2150, 3300)).unwrap();
        assert_eq!((m.label().as_str(), m.w, m.h), ("Folio_F4 (borderless)", 215.0, 330.0));
        // tetap sama setelah disimpan ke config.txt
        assert_eq!(Media::saved(&m.key), Some(m));
        assert!(media(300, "x", (0, 0)).is_none());
    }

    /// Tidak memakai kertas: hanya membaca apa kata driver.
    #[test]
    #[ignore]
    fn printer_windows_asli() {
        let all = list();
        assert!(!all.is_empty());
        for (n, _) in all {
            let at = std::time::Instant::now();
            println!("{n}: {:?}\n{:?} {:?}", caps(&n), reasons(&n), at.elapsed());
        }
    }
}
