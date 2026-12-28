use crate::shell;
use std::sync::{Arc, Condvar, Mutex};
use trawl::win;
use windows_sys::Win32::Graphics::Gdi::{DIBSECTION, DeleteObject, GetObjectW, HBITMAP};
use windows_sys::Win32::System::Com::{COINIT_APARTMENTTHREADED, COINIT_DISABLE_OLE1DDE, CoInitializeEx};
use windows_sys::Win32::UI::Shell::{SHFILEINFOW, SHGFI_SMALLICON, SHGFI_SYSICONINDEX, SHGetFileInfoW};

const THREADS: usize = 2;
const WAITING: usize = 200;

#[derive(Clone, PartialEq)]
pub enum Wanted {
    Icon(String),
    Thumbnail(String, i32),
}

pub struct Bitmap(pub HBITMAP);

unsafe impl Send for Bitmap {}

impl Bitmap {
    pub fn new(bitmap: HBITMAP) -> Bitmap {
        let mut section: DIBSECTION = unsafe { std::mem::zeroed() };
        let size = std::mem::size_of::<DIBSECTION>() as i32;
        let got = unsafe { GetObjectW(bitmap, size, (&raw mut section).cast()) };
        let shape = &section.dsBm;
        if got == size && shape.bmBitsPixel == 32 && !shape.bmBits.is_null() {
            let count = shape.bmWidth.max(0) as usize * shape.bmHeight.unsigned_abs() as usize;
            let pixels = unsafe { std::slice::from_raw_parts_mut(shape.bmBits.cast::<[u8; 4]>(), count) };
            if pixels.iter().all(|pixel| pixel[3] == 0) {
                pixels.iter_mut().for_each(|pixel| pixel[3] = 255);
            } else if pixels.iter().any(|&[b, g, r, a]| b.max(g).max(r) > a) {
                for [b, g, r, a] in pixels {
                    let blend = |color: &mut u8| *color = (*color as u16 * *a as u16 / 255) as u8;
                    [b, g, r].into_iter().for_each(blend);
                }
            }
        }
        Bitmap(bitmap)
    }
}

impl Drop for Bitmap {
    fn drop(&mut self) {
        unsafe { DeleteObject(self.0) };
    }
}

pub enum Picture {
    Icon { path: String, index: i32 },
    Thumbnail { path: String, size: i32, bitmap: Option<Bitmap> },
}

type Queue = Arc<(Mutex<Vec<Wanted>>, Condvar)>;

pub struct Pictures(Queue);

fn icon(path: &str) -> i32 {
    let mut info: SHFILEINFOW = unsafe { std::mem::zeroed() };
    let size = std::mem::size_of::<SHFILEINFOW>() as u32;
    unsafe { SHGetFileInfoW(win::wide(path).as_ptr(), 0, &mut info, size, SHGFI_SYSICONINDEX | SHGFI_SMALLICON) };
    info.iIcon
}

impl Pictures {
    pub fn start(post: impl Fn(Picture) + Clone + Send + 'static) -> Pictures {
        let queue: Queue = Arc::default();
        for _ in 0..THREADS {
            let (queue, post) = (queue.clone(), post.clone());
            std::thread::spawn(move || {
                unsafe { CoInitializeEx(std::ptr::null(), (COINIT_APARTMENTTHREADED | COINIT_DISABLE_OLE1DDE) as u32) };
                loop {
                    let wanted = {
                        let mut waiting = queue.0.lock().unwrap();
                        loop {
                            match waiting.pop() {
                                Some(wanted) => break wanted,
                                None => waiting = queue.1.wait(waiting).unwrap(),
                            }
                        }
                    };
                    post(match wanted {
                        Wanted::Icon(path) => Picture::Icon { index: icon(&path), path },
                        Wanted::Thumbnail(path, size) => {
                            let bitmap = shell::picture(&path, size, false).map(Bitmap::new);
                            Picture::Thumbnail { path, size, bitmap }
                        }
                    });
                }
            });
        }
        Pictures(queue)
    }

    pub fn want(&self, wanted: Wanted) {
        let mut waiting = self.0.0.lock().unwrap();
        if !waiting.contains(&wanted) {
            waiting.push(wanted);
            let excess = waiting.len().saturating_sub(WAITING);
            waiting.drain(..excess);
            self.0.1.notify_one();
        }
    }
}
