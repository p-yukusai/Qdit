//! Minimal Windows thumbnail provider for `.qdit` files.
//!
//! Compiled as a cdylib by `build.rs` and embedded into the editor. It reads
//! the BMP thumbnail from the QDIT container and returns it as an HBITMAP.

#![allow(non_snake_case, non_upper_case_globals)]

use std::ffi::c_void;

type HRESULT = i32;
const S_OK: HRESULT = 0;
const S_FALSE: HRESULT = 1;
const E_POINTER: HRESULT = 0x8000_4003u32 as i32;
const E_NOINTERFACE: HRESULT = 0x8000_4002u32 as i32;
const E_FAIL: HRESULT = 0x8000_4005u32 as i32;
const CLASS_E_CLASSNOTAVAILABLE: HRESULT = 0x8004_0111u32 as i32;
const CLASS_E_NOAGGREGATION: HRESULT = 0x8004_0110u32 as i32;
const WTSAT_ARGB: u32 = 2;
const MAX_FILE: usize = 64 * 1024 * 1024;

#[repr(C)]
#[derive(Clone, Copy, PartialEq, Eq)]
struct Guid {
    data1: u32,
    data2: u16,
    data3: u16,
    data4: [u8; 8],
}

const CLSID_HANDLER: Guid = Guid {
    data1: 0x4c9b_2f6e,
    data2: 0x7a3d,
    data3: 0x4f1b,
    data4: [0x9e, 0x52, 0x8c, 0x6a, 0x1d, 0x2b, 0x7e, 0x30],
};
const IID_IUNKNOWN: Guid = Guid {
    data1: 0,
    data2: 0,
    data3: 0,
    data4: [0xc0, 0, 0, 0, 0, 0, 0, 0x46],
};
const IID_ICLASSFACTORY: Guid = Guid {
    data1: 1,
    data2: 0,
    data3: 0,
    data4: [0xc0, 0, 0, 0, 0, 0, 0, 0x46],
};
const IID_IINITIALIZEWITHSTREAM: Guid = Guid {
    data1: 0xb824_b49d,
    data2: 0x22ac,
    data3: 0x4161,
    data4: [0xac, 0x8a, 0x99, 0x16, 0xe8, 0xfa, 0x3f, 0x7f],
};
const IID_ITHUMBNAILPROVIDER: Guid = Guid {
    data1: 0xe357_fccd,
    data2: 0xa995,
    data3: 0x4576,
    data4: [0xb0, 0x1f, 0x23, 0x46, 0x30, 0x15, 0x4e, 0x96],
};

type QueryInterfaceFn =
    unsafe extern "system" fn(*mut c_void, *const Guid, *mut *mut c_void) -> HRESULT;
type AddRefFn = unsafe extern "system" fn(*mut c_void) -> u32;
type ReleaseFn = unsafe extern "system" fn(*mut c_void) -> u32;

#[repr(C)]
struct ThumbVtbl {
    query_interface: QueryInterfaceFn,
    add_ref: AddRefFn,
    release: ReleaseFn,
    get_thumbnail:
        unsafe extern "system" fn(*mut c_void, u32, *mut *mut c_void, *mut u32) -> HRESULT,
}

#[repr(C)]
struct InitVtbl {
    query_interface: QueryInterfaceFn,
    add_ref: AddRefFn,
    release: ReleaseFn,
    initialize: unsafe extern "system" fn(*mut c_void, *mut c_void, u32) -> HRESULT,
}

#[repr(C)]
struct ClassFactoryVtbl {
    query_interface: QueryInterfaceFn,
    add_ref: AddRefFn,
    release: ReleaseFn,
    create_instance:
        unsafe extern "system" fn(*mut c_void, *mut c_void, *const Guid, *mut *mut c_void) -> HRESULT,
    lock_server: unsafe extern "system" fn(*mut c_void, i32) -> HRESULT,
}

#[repr(C)]
struct ThumbIface {
    lpvtbl: *const ThumbVtbl,
    owner: *mut Provider,
}

#[repr(C)]
struct InitIface {
    lpvtbl: *const InitVtbl,
    owner: *mut Provider,
}

struct Provider {
    refs: u32,
    stream: *mut c_void,
    thumb: ThumbIface,
    init: InitIface,
}

struct ClassFactory {
    lpvtbl: *const ClassFactoryVtbl,
    refs: u32,
}

#[repr(C)]
struct StreamVtbl {
    query_interface: *const c_void,
    add_ref: AddRefFn,
    release: ReleaseFn,
    read: unsafe extern "system" fn(*mut c_void, *mut u8, u32, *mut u32) -> HRESULT,
}

#[repr(C)]
struct BitmapInfoHeader {
    bi_size: u32,
    bi_width: i32,
    bi_height: i32,
    bi_planes: u16,
    bi_bit_count: u16,
    bi_compression: u32,
    bi_size_image: u32,
    bi_x_pels_per_meter: i32,
    bi_y_pels_per_meter: i32,
    bi_clr_used: u32,
    bi_clr_important: u32,
}

#[repr(C)]
struct BitmapInfo {
    header: BitmapInfoHeader,
    colours: [u32; 3],
}

#[link(name = "gdi32")]
unsafe extern "system" {
    fn CreateDIBSection(
        hdc: *mut c_void,
        pbmi: *const BitmapInfo,
        usage: u32,
        ppv_bits: *mut *mut c_void,
        hsection: *mut c_void,
        offset: u32,
    ) -> *mut c_void;
}

fn stream_add_ref(stream: *mut c_void) -> u32 {
    if stream.is_null() {
        return 0;
    }
    unsafe {
        let vtbl = *(stream as *mut *const StreamVtbl);
        ((*vtbl).add_ref)(stream)
    }
}

fn stream_release(stream: *mut c_void) -> u32 {
    if stream.is_null() {
        return 0;
    }
    unsafe {
        let vtbl = *(stream as *mut *const StreamVtbl);
        ((*vtbl).release)(stream)
    }
}

fn stream_read_all(stream: *mut c_void) -> Option<Vec<u8>> {
    if stream.is_null() {
        return None;
    }
    unsafe {
        let vtbl = *(stream as *mut *const StreamVtbl);
        let read = (*vtbl).read;
        let mut out = Vec::new();
        let mut chunk = [0u8; 8192];
        loop {
            let mut got = 0u32;
            let hr = read(
                stream,
                chunk.as_mut_ptr(),
                chunk.len() as u32,
                &mut got,
            );
            if hr < 0 || got == 0 {
                break;
            }
            out.extend_from_slice(&chunk[..got as usize]);
            if out.len() > MAX_FILE {
                return None;
            }
        }
        Some(out)
    }
}

fn embedded_bmp(bytes: &[u8]) -> Option<&[u8]> {
    if bytes.len() < 32 || &bytes[..8] != b"QDITPRJ\0" {
        return None;
    }
    let flags = u32::from_le_bytes(bytes[12..16].try_into().ok()?);
    if flags & 2 == 0 {
        return None;
    }
    let json_len = u64::from_le_bytes(bytes[16..24].try_into().ok()?) as usize;
    let thumb_len = u64::from_le_bytes(bytes[24..32].try_into().ok()?) as usize;
    if thumb_len == 0 {
        return None;
    }
    let start = 32usize.checked_add(json_len)?;
    let end = start.checked_add(thumb_len)?;
    bytes.get(start..end)
}

fn bmp_to_hbitmap(bmp: &[u8]) -> Option<*mut c_void> {
    if bmp.len() < 54 || &bmp[..2] != b"BM" {
        return None;
    }
    let pixel_offset = u32::from_le_bytes(bmp[10..14].try_into().ok()?) as usize;
    let width = i32::from_le_bytes(bmp[18..22].try_into().ok()?);
    let height = i32::from_le_bytes(bmp[22..26].try_into().ok()?);
    let bpp = u16::from_le_bytes(bmp[28..30].try_into().ok()?);
    let compression = u32::from_le_bytes(bmp[30..34].try_into().ok()?);
    if width <= 0 || height == 0 || compression != 0 || !(bpp == 24 || bpp == 32) {
        return None;
    }
    let w = width as u32;
    let h = height.unsigned_abs();
    let bytes_per_pixel = (bpp / 8) as usize;
    let row = ((w as usize * bpp as usize + 31) / 32) * 4;
    let end = pixel_offset.checked_add(row.checked_mul(h as usize)?)?;
    if end > bmp.len() {
        return None;
    }
    let mut bits: *mut c_void = std::ptr::null_mut();
    let info = BitmapInfo {
        header: BitmapInfoHeader {
            bi_size: std::mem::size_of::<BitmapInfoHeader>() as u32,
            bi_width: w as i32,
            bi_height: -(h as i32),
            bi_planes: 1,
            bi_bit_count: 32,
            bi_compression: 0,
            bi_size_image: w * h * 4,
            bi_x_pels_per_meter: 0,
            bi_y_pels_per_meter: 0,
            bi_clr_used: 0,
            bi_clr_important: 0,
        },
        colours: [0; 3],
    };
    let bitmap = unsafe {
        CreateDIBSection(
            std::ptr::null_mut(),
            &info,
            0,
            &mut bits,
            std::ptr::null_mut(),
            0,
        )
    };
    if bitmap.is_null() || bits.is_null() {
        return None;
    }
    let dst = unsafe { std::slice::from_raw_parts_mut(bits as *mut u8, (w * h * 4) as usize) };
    let top_down = height < 0;
    for y in 0..h as usize {
        let source_y = if top_down { y } else { h as usize - 1 - y };
        let src = &bmp[pixel_offset + source_y * row..pixel_offset + (source_y + 1) * row];
        for x in 0..w as usize {
            let i = x * bytes_per_pixel;
            let o = (y * w as usize + x) * 4;
            dst[o] = src[i];
            dst[o + 1] = src[i + 1];
            dst[o + 2] = src[i + 2];
            dst[o + 3] = if bpp == 32 { src[i + 3] } else { 255 };
        }
    }
    Some(bitmap)
}

unsafe fn provider_from_thumb(this: *mut c_void) -> *mut Provider {
    let iface = this as *mut ThumbIface;
    unsafe { (*iface).owner }
}

unsafe fn provider_from_init(this: *mut c_void) -> *mut Provider {
    let iface = this as *mut InitIface;
    unsafe { (*iface).owner }
}

unsafe fn thumb_query_interface(
    this: *mut c_void,
    iid: *const Guid,
    ppv: *mut *mut c_void,
) -> HRESULT {
    if ppv.is_null() {
        return E_POINTER;
    }
    unsafe { *ppv = std::ptr::null_mut() };
    let owner = unsafe { provider_from_thumb(this) };
    let wanted = unsafe { *iid };
    if wanted == IID_IUNKNOWN || wanted == IID_ITHUMBNAILPROVIDER {
        unsafe { *ppv = this };
    } else if wanted == IID_IINITIALIZEWITHSTREAM {
        unsafe { *ppv = &mut (*owner).init as *mut InitIface as *mut c_void };
    } else {
        return E_NOINTERFACE;
    }
    unsafe { provider_add_ref(owner) };
    S_OK
}

unsafe fn init_query_interface(
    this: *mut c_void,
    iid: *const Guid,
    ppv: *mut *mut c_void,
) -> HRESULT {
    if ppv.is_null() {
        return E_POINTER;
    }
    unsafe { *ppv = std::ptr::null_mut() };
    let owner = unsafe { provider_from_init(this) };
    let wanted = unsafe { *iid };
    if wanted == IID_IUNKNOWN || wanted == IID_IINITIALIZEWITHSTREAM {
        unsafe { *ppv = this };
    } else if wanted == IID_ITHUMBNAILPROVIDER {
        unsafe { *ppv = &mut (*owner).thumb as *mut ThumbIface as *mut c_void };
    } else {
        return E_NOINTERFACE;
    }
    unsafe { provider_add_ref(owner) };
    S_OK
}

unsafe fn provider_add_ref(owner: *mut Provider) -> u32 {
    unsafe {
        (*owner).refs += 1;
        (*owner).refs
    }
}

unsafe fn provider_release(owner: *mut Provider) -> u32 {
    unsafe {
        (*owner).refs -= 1;
        if (*owner).refs == 0 {
            let stream = (*owner).stream;
            if !stream.is_null() {
                stream_release(stream);
            }
            drop(Box::from_raw(owner));
            0
        } else {
            (*owner).refs
        }
    }
}

unsafe extern "system" fn thumb_qi(
    this: *mut c_void,
    iid: *const Guid,
    ppv: *mut *mut c_void,
) -> HRESULT {
    unsafe { thumb_query_interface(this, iid, ppv) }
}
unsafe extern "system" fn thumb_add_ref(this: *mut c_void) -> u32 {
    unsafe { provider_add_ref(provider_from_thumb(this)) }
}
unsafe extern "system" fn thumb_release(this: *mut c_void) -> u32 {
    unsafe { provider_release(provider_from_thumb(this)) }
}
unsafe extern "system" fn init_qi(
    this: *mut c_void,
    iid: *const Guid,
    ppv: *mut *mut c_void,
) -> HRESULT {
    unsafe { init_query_interface(this, iid, ppv) }
}
unsafe extern "system" fn init_add_ref(this: *mut c_void) -> u32 {
    unsafe { provider_add_ref(provider_from_init(this)) }
}
unsafe extern "system" fn init_release(this: *mut c_void) -> u32 {
    unsafe { provider_release(provider_from_init(this)) }
}

unsafe extern "system" fn init_initialize(
    this: *mut c_void,
    stream: *mut c_void,
    _mode: u32,
) -> HRESULT {
    if stream.is_null() {
        return E_POINTER;
    }
    let owner = unsafe { provider_from_init(this) };
    unsafe {
        if !(*owner).stream.is_null() {
            stream_release((*owner).stream);
        }
        stream_add_ref(stream);
        (*owner).stream = stream;
    }
    S_OK
}

unsafe extern "system" fn get_thumbnail(
    this: *mut c_void,
    _cx: u32,
    phbmp: *mut *mut c_void,
    alpha_type: *mut u32,
) -> HRESULT {
    if phbmp.is_null() || alpha_type.is_null() {
        return E_POINTER;
    }
    unsafe {
        *phbmp = std::ptr::null_mut();
        *alpha_type = WTSAT_ARGB;
    }
    let owner = unsafe { provider_from_thumb(this) };
    let Some(bytes) = stream_read_all(unsafe { (*owner).stream }) else {
        return E_FAIL;
    };
    let Some(bmp) = embedded_bmp(&bytes) else {
        return E_FAIL;
    };
    let Some(bitmap) = bmp_to_hbitmap(bmp) else {
        return E_FAIL;
    };
    unsafe { *phbmp = bitmap };
    S_OK
}

static THUMB_VTBL: ThumbVtbl = ThumbVtbl {
    query_interface: thumb_qi,
    add_ref: thumb_add_ref,
    release: thumb_release,
    get_thumbnail,
};
static INIT_VTBL: InitVtbl = InitVtbl {
    query_interface: init_qi,
    add_ref: init_add_ref,
    release: init_release,
    initialize: init_initialize,
};

unsafe extern "system" fn factory_qi(
    this: *mut c_void,
    iid: *const Guid,
    ppv: *mut *mut c_void,
) -> HRESULT {
    if ppv.is_null() {
        return E_POINTER;
    }
    unsafe { *ppv = std::ptr::null_mut() };
    let wanted = unsafe { *iid };
    if wanted != IID_IUNKNOWN && wanted != IID_ICLASSFACTORY {
        return E_NOINTERFACE;
    }
    let factory = this as *mut ClassFactory;
    unsafe {
        (*factory).refs += 1;
        *ppv = this;
    }
    S_OK
}
unsafe extern "system" fn factory_add_ref(this: *mut c_void) -> u32 {
    let factory = this as *mut ClassFactory;
    unsafe {
        (*factory).refs += 1;
        (*factory).refs
    }
}
unsafe extern "system" fn factory_release(this: *mut c_void) -> u32 {
    let factory = this as *mut ClassFactory;
    unsafe {
        (*factory).refs -= 1;
        if (*factory).refs == 0 {
            drop(Box::from_raw(factory));
            0
        } else {
            (*factory).refs
        }
    }
}
unsafe extern "system" fn factory_create(
    this: *mut c_void,
    _outer: *mut c_void,
    iid: *const Guid,
    ppv: *mut *mut c_void,
) -> HRESULT {
    if !_outer.is_null() {
        return CLASS_E_NOAGGREGATION;
    }
    if ppv.is_null() {
        return E_POINTER;
    }
    let mut provider = Box::new(Provider {
        refs: 1,
        stream: std::ptr::null_mut(),
        thumb: ThumbIface {
            lpvtbl: &THUMB_VTBL,
            owner: std::ptr::null_mut(),
        },
        init: InitIface {
            lpvtbl: &INIT_VTBL,
            owner: std::ptr::null_mut(),
        },
    });
    let owner = &mut *provider as *mut Provider;
    provider.thumb.owner = owner;
    provider.init.owner = owner;
    let raw = Box::into_raw(provider);
    let thumb = unsafe { &mut (*raw).thumb as *mut ThumbIface as *mut c_void };
    let hr = unsafe { thumb_query_interface(thumb, iid, ppv) };
    unsafe { provider_release(raw) };
    let _ = this;
    hr
}
unsafe extern "system" fn factory_lock(this: *mut c_void, _lock: i32) -> HRESULT {
    let _ = this;
    S_OK
}

static FACTORY_VTBL: ClassFactoryVtbl = ClassFactoryVtbl {
    query_interface: factory_qi,
    add_ref: factory_add_ref,
    release: factory_release,
    create_instance: factory_create,
    lock_server: factory_lock,
};

#[no_mangle]
pub extern "system" fn DllGetClassObject(
    clsid: *const Guid,
    iid: *const Guid,
    ppv: *mut *mut c_void,
) -> HRESULT {
    if ppv.is_null() || clsid.is_null() || iid.is_null() {
        return E_POINTER;
    }
    if unsafe { *clsid } != CLSID_HANDLER {
        return CLASS_E_CLASSNOTAVAILABLE;
    }
    let factory = Box::into_raw(Box::new(ClassFactory {
        lpvtbl: &FACTORY_VTBL,
        refs: 1,
    })) as *mut c_void;
    let hr = unsafe { factory_qi(factory, iid, ppv) };
    unsafe { factory_release(factory) };
    hr
}

#[no_mangle]
pub extern "system" fn DllCanUnloadNow() -> HRESULT {
    S_FALSE
}
