//! Isolated Windows COM FFI boundary for `stanish_thumb.dll`.
//!
//! Implements `IInitializeWithStream` + `IThumbnailProvider` so Windows
//! Explorer hosts this handler safely out-of-process in `dllhost.exe`.

use std::ffi::c_void;
use std::io::{self, Read, Seek, SeekFrom};
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::Mutex;

use windows::core::{implement, IUnknown, Interface, Result as WinResult, GUID, HRESULT};
use windows::Win32::Foundation::{
    BOOL, CLASS_E_CLASSNOTAVAILABLE, CLASS_E_NOAGGREGATION, E_FAIL, E_INVALIDARG, E_POINTER,
    E_UNEXPECTED, S_FALSE, S_OK,
};
use windows::Win32::Graphics::Gdi::{
    CreateDIBSection, BITMAPINFO, BITMAPINFOHEADER, BI_RGB, DIB_RGB_COLORS, HBITMAP,
};
use windows::Win32::System::Com::{
    IClassFactory, IClassFactory_Impl, IStream, STATFLAG_NONAME, STATSTG, STREAM_SEEK_CUR,
    STREAM_SEEK_END, STREAM_SEEK_SET,
};
use windows::Win32::UI::Shell::PropertiesSystem::{
    IInitializeWithStream, IInitializeWithStream_Impl,
};
use windows::Win32::UI::Shell::{
    IThumbnailProvider, IThumbnailProvider_Impl, WTSAT_ARGB, WTS_ALPHATYPE,
};

use crate::decode::{decode_thumbnail_from_reader, downscale_to_premultiplied_bgra};

/// Unique COM CLSID for StAnish View's Explorer Thumbnail Provider:
/// `{4C8B6E2A-9D31-4F75-A618-3E5B2D9C7A41}`.
pub const THUMBNAIL_PROVIDER_CLSID: GUID = GUID::from_u128(0x4c8b6e2a_9d31_4f75_a618_3e5b2d9c7a41);

static ACTIVE_OBJECTS: AtomicU32 = AtomicU32::new(0);
static SERVER_LOCKS: AtomicU32 = AtomicU32::new(0);

/// Adapts a Windows COM `IStream` to `std::io::Read + std::io::Seek`.
struct ComStreamReader {
    stream: IStream,
}

impl ComStreamReader {
    fn new(stream: IStream) -> Self {
        Self { stream }
    }

    fn total_size(&self) -> io::Result<u64> {
        let mut stat = STATSTG::default();
        // SAFETY: `stat` is a valid out-pointer and `self.stream` is a live COM
        // `IStream` reference.
        let stat_res = unsafe { self.stream.Stat(&mut stat, STATFLAG_NONAME) };
        if stat_res.is_ok() {
            return Ok(stat.cbSize);
        }
        let mut end_pos = 0u64;
        // SAFETY: `end_pos` is a valid out-pointer for `IStream::Seek`.
        unsafe {
            self.stream
                .Seek(0, STREAM_SEEK_END, Some(&mut end_pos))
                .map_err(|e| io::Error::other(e.to_string()))?;
            self.stream
                .Seek(0, STREAM_SEEK_SET, None)
                .map_err(|e| io::Error::other(e.to_string()))?;
        }
        Ok(end_pos)
    }
}

impl Read for ComStreamReader {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if buf.is_empty() {
            return Ok(0);
        }
        let to_read = u32::try_from(buf.len()).unwrap_or(u32::MAX);
        let mut read_bytes = 0u32;
        // SAFETY: `buf` is writable for `to_read` bytes and `read_bytes` is a
        // valid out-pointer.
        let hr = unsafe {
            self.stream.Read(
                buf.as_mut_ptr().cast::<c_void>(),
                to_read,
                Some(&mut read_bytes),
            )
        };
        if hr.is_err() {
            return Err(io::Error::other(format!("IStream::Read failed: {hr:?}")));
        }
        Ok(read_bytes as usize)
    }
}

impl Seek for ComStreamReader {
    fn seek(&mut self, pos: SeekFrom) -> io::Result<u64> {
        let (offset, origin) = match pos {
            SeekFrom::Start(n) => (
                i64::try_from(n)
                    .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "seek overflow"))?,
                STREAM_SEEK_SET,
            ),
            SeekFrom::Current(n) => (n, STREAM_SEEK_CUR),
            SeekFrom::End(n) => (n, STREAM_SEEK_END),
        };
        let mut new_pos = 0u64;
        // SAFETY: `new_pos` is a valid out-pointer for `IStream::Seek`.
        unsafe {
            self.stream
                .Seek(offset, origin, Some(&mut new_pos))
                .map_err(|e| io::Error::other(e.to_string()))?;
        }
        Ok(new_pos)
    }
}

/// Creates a top-down 32-bit premultiplied BGRA `HBITMAP` from `bgra` bytes.
fn create_hbitmap_from_bgra(width: u32, height: u32, bgra: &[u8]) -> WinResult<HBITMAP> {
    let w_i32 = i32::try_from(width).map_err(|_| windows::core::Error::from(E_FAIL))?;
    let h_i32 = i32::try_from(height).map_err(|_| windows::core::Error::from(E_FAIL))?;
    let bmi = BITMAPINFO {
        bmiHeader: BITMAPINFOHEADER {
            biSize: u32::try_from(std::mem::size_of::<BITMAPINFOHEADER>()).unwrap_or(40),
            biWidth: w_i32,
            // Negative height selects a top-down DIB matching row-0-first BGRA.
            biHeight: -h_i32,
            biPlanes: 1,
            biBitCount: 32,
            biCompression: BI_RGB.0,
            ..Default::default()
        },
        ..Default::default()
    };
    let mut bits: *mut c_void = std::ptr::null_mut();
    // SAFETY: `bmi` is initialized, `bits` receives the DIB pixel buffer owned
    // by the returned `HBITMAP`, and we copy exact `bgra.len()` bytes when
    // `CreateDIBSection` succeeds with a non-null buffer.
    let hbmp = unsafe { CreateDIBSection(None, &bmi, DIB_RGB_COLORS, &mut bits, None, 0)? };
    if bits.is_null() {
        return Err(E_FAIL.into());
    }
    // SAFETY: `CreateDIBSection` allocated `width * height * 4` bytes at `bits`,
    // which matches `bgra.len()`.
    unsafe {
        std::ptr::copy_nonoverlapping(bgra.as_ptr(), bits.cast::<u8>(), bgra.len());
    }
    Ok(hbmp)
}

#[implement(IInitializeWithStream, IThumbnailProvider)]
struct ThumbnailProvider {
    stream: Mutex<Option<IStream>>,
}

impl ThumbnailProvider {
    fn new() -> Self {
        ACTIVE_OBJECTS.fetch_add(1, Ordering::Relaxed);
        Self {
            stream: Mutex::new(None),
        }
    }
}

impl Drop for ThumbnailProvider {
    fn drop(&mut self) {
        ACTIVE_OBJECTS.fetch_sub(1, Ordering::Relaxed);
    }
}

impl IInitializeWithStream_Impl for ThumbnailProvider_Impl {
    fn Initialize(&self, pstream: Option<&IStream>, _grfmode: u32) -> WinResult<()> {
        let Some(stream) = pstream else {
            return Err(E_INVALIDARG.into());
        };
        let mut guard = self
            .stream
            .lock()
            .map_err(|_| windows::core::Error::from(E_FAIL))?;
        if guard.is_some() {
            return Err(E_UNEXPECTED.into());
        }
        *guard = Some(stream.clone());
        Ok(())
    }
}

impl IThumbnailProvider_Impl for ThumbnailProvider_Impl {
    fn GetThumbnail(
        &self,
        cx: u32,
        phbmp: *mut HBITMAP,
        pdwalpha: *mut WTS_ALPHATYPE,
    ) -> WinResult<()> {
        if phbmp.is_null() || pdwalpha.is_null() {
            return Err(E_POINTER.into());
        }
        // SAFETY: Both pointers were checked non-null above; zero-initialize
        // outputs per COM contract before any fallible work.
        unsafe {
            *phbmp = HBITMAP::default();
            *pdwalpha = WTSAT_ARGB;
        }
        let stream = {
            let guard = self
                .stream
                .lock()
                .map_err(|_| windows::core::Error::from(E_FAIL))?;
            guard
                .clone()
                .ok_or_else(|| windows::core::Error::from(E_UNEXPECTED))?
        };

        let max_edge = cx.clamp(16, 1024);
        let decoded = catch_unwind(AssertUnwindSafe(move || {
            let mut reader = ComStreamReader::new(stream);
            let total_size = reader.total_size().ok()?;
            reader.seek(SeekFrom::Start(0)).ok()?;
            let preview = decode_thumbnail_from_reader(reader, total_size)?;
            downscale_to_premultiplied_bgra(&preview, max_edge)
        }));

        let Ok(Some((w, h, bgra))) = decoded else {
            return Err(E_FAIL.into());
        };
        let hbmp = create_hbitmap_from_bgra(w, h, &bgra)?;
        // SAFETY: Caller-supplied out-pointers were validated non-null above.
        unsafe {
            *phbmp = hbmp;
            *pdwalpha = WTSAT_ARGB;
        }
        Ok(())
    }
}

#[implement(IClassFactory)]
struct ThumbnailClassFactory;

impl ThumbnailClassFactory {
    fn new() -> Self {
        ACTIVE_OBJECTS.fetch_add(1, Ordering::Relaxed);
        Self
    }
}

impl Drop for ThumbnailClassFactory {
    fn drop(&mut self) {
        ACTIVE_OBJECTS.fetch_sub(1, Ordering::Relaxed);
    }
}

impl IClassFactory_Impl for ThumbnailClassFactory_Impl {
    fn CreateInstance(
        &self,
        punkouter: Option<&IUnknown>,
        riid: *const GUID,
        ppvobject: *mut *mut c_void,
    ) -> WinResult<()> {
        if ppvobject.is_null() || riid.is_null() {
            return Err(E_POINTER.into());
        }
        // SAFETY: `ppvobject` was checked non-null above.
        unsafe {
            *ppvobject = std::ptr::null_mut();
        }
        if punkouter.is_some() {
            return Err(CLASS_E_NOAGGREGATION.into());
        }
        let provider: IThumbnailProvider = ThumbnailProvider::new().into();
        // SAFETY: `riid` and `ppvobject` are valid COM pointers verified non-null.
        unsafe { provider.query(riid, ppvobject).ok() }
    }

    fn LockServer(&self, flock: BOOL) -> WinResult<()> {
        if flock.as_bool() {
            SERVER_LOCKS.fetch_add(1, Ordering::Relaxed);
        } else {
            SERVER_LOCKS.fetch_sub(1, Ordering::Relaxed);
        }
        Ok(())
    }
}

/// Standard COM DLL class-object entrypoint invoked by `dllhost.exe` / Explorer.
///
/// # Safety
/// `rclsid`, `riid`, and `ppv` must follow the Windows COM `DllGetClassObject`
/// ABI contract.
#[no_mangle]
#[allow(non_snake_case)]
pub unsafe extern "system" fn DllGetClassObject(
    rclsid: *const GUID,
    riid: *const GUID,
    ppv: *mut *mut c_void,
) -> HRESULT {
    if ppv.is_null() || rclsid.is_null() || riid.is_null() {
        return E_POINTER;
    }
    // SAFETY: `ppv` is validated non-null above.
    unsafe {
        *ppv = std::ptr::null_mut();
    }
    // SAFETY: `rclsid` is validated non-null above.
    if unsafe { *rclsid } != THUMBNAIL_PROVIDER_CLSID {
        return CLASS_E_CLASSNOTAVAILABLE;
    }
    let factory: IClassFactory = ThumbnailClassFactory::new().into();
    // SAFETY: `riid` and `ppv` are validated non-null COM pointers.
    unsafe { factory.query(riid, ppv) }
}

/// Standard COM DLL unload query entrypoint.
///
/// # Safety
/// Called by the Windows COM runtime with no pointer arguments.
#[no_mangle]
#[allow(non_snake_case)]
pub unsafe extern "system" fn DllCanUnloadNow() -> HRESULT {
    if ACTIVE_OBJECTS.load(Ordering::Relaxed) == 0 && SERVER_LOCKS.load(Ordering::Relaxed) == 0 {
        S_OK
    } else {
        S_FALSE
    }
}
