//! File and RTL services for the real acquisition code. No external I/O.
use super::*;
use crate::{host, nt::Pvoid};
use core::{cell::RefCell, ptr};
use std::{boxed::Box, string::String, vec::Vec};

const FILE: usize = 0x7f71;
const POLICY: FirmwarePolicy = FirmwarePolicy {
    boot42: 0x1b2a1000,
    prepare: true,
    tolerate_missing: false,
    load_logs: true,
};
#[derive(Default)]
struct State {
    missing: u8,
    fail: u8,
    eof: i64,
    opens: Vec<String>,
    closes: usize,
    reads: usize,
    paths: usize,
    strings: isize,
    bad_args: bool,
    exact_fixture: bool,
    gm200_fixture: bool,
    gm200_missing: Option<usize>,
    gm200_short: Option<usize>,
    gm200_real: Option<Vec<Vec<u8>>>,
    reported_read: Option<usize>,
    read_status: i32,
}
std::thread_local! {static STATE:RefCell<State>=RefCell::default();}
fn state<T>(f: impl FnOnce(&mut State) -> T) -> T {
    STATE.with_borrow_mut(f)
}
fn reset(missing: u8, fail: u8, eof: i64) {
    state(|s| {
        *s = State {
            missing,
            fail,
            eof,
            ..State::default()
        }
    })
}
fn acquire(policy: FirmwarePolicy) -> Result<FirmwareResources, NvStatus> {
    unsafe { FirmwareResources::acquire(ptr::dangling_mut(), policy) }
}
fn check_done(before: isize) {
    assert_eq!(host::pool_balance(), before);
    state(|s| {
        assert!(!s.bad_args);
        assert_eq!(s.strings, 0);
        assert!(s.reads <= s.closes && s.closes <= s.opens.len());
    });
}

// Each string owns exactly MaximumLength/2 units, even when the caller
// truncates Length in place to retain the parent directory.
unsafe fn string(dest: *mut UnicodeString, name: &str) {
    let mut units: Vec<_> = name.encode_utf16().collect();
    let length = (2 * units.len()) as u16;
    units.push(0);
    let buffer = Box::into_raw(units.into_boxed_slice()).cast::<u16>();
    unsafe {
        dest.write(UnicodeString {
            buffer,
            length,
            maximum_length: length + 2,
        })
    }
    state(|s| s.strings += 1);
}
#[unsafe(no_mangle)]
unsafe extern "system" fn IoQueryFullDriverPath(
    _: *mut DriverObject,
    dest: *mut UnicodeString,
) -> i32 {
    state(|s| s.paths += 1);
    unsafe { string(dest, r"\DriverStore\A\driver.sys") };
    if state(|s| s.fail) == 1 {
        -1
    } else {
        0
    }
}
#[unsafe(no_mangle)]
unsafe extern "system" fn RtlFreeUnicodeString(v: *mut UnicodeString) {
    let v = unsafe { &mut *v };
    let slice = ptr::slice_from_raw_parts_mut(v.buffer, usize::from(v.maximum_length / 2));
    unsafe { drop(Box::from_raw(slice)) }
    *v = UnicodeString::empty();
    state(|s| s.strings -= 1);
}
#[unsafe(no_mangle)]
unsafe extern "system" fn RtlInitAnsiString(dest: *mut AnsiString, src: *const core::ffi::c_char) {
    let length = unsafe { CStr::from_ptr(src) }.to_bytes().len() as u16;
    unsafe {
        dest.write(AnsiString {
            buffer: src.cast_mut(),
            length,
            maximum_length: length + 1,
        })
    }
}
#[unsafe(no_mangle)]
unsafe extern "system" fn RtlAnsiStringToUnicodeString(
    dest: *mut UnicodeString,
    src: *const AnsiString,
    allocate: u8,
) -> i32 {
    state(|s| s.bad_args |= allocate != 1);
    let name = unsafe { CStr::from_ptr((*src).buffer) }.to_string_lossy();
    unsafe { string(dest, &name) };
    if state(|s| s.fail) == 2 {
        -1
    } else {
        0
    }
}
#[unsafe(no_mangle)]
unsafe extern "system" fn RtlCopyUnicodeString(
    dest: *mut UnicodeString,
    src: *const UnicodeString,
) {
    let (dest, src) = unsafe { (&mut *dest, &*src) };
    dest.length = dest.maximum_length.min(src.length);
    unsafe { ptr::copy_nonoverlapping(src.buffer, dest.buffer, usize::from(dest.length / 2)) }
}
#[unsafe(no_mangle)]
unsafe extern "system" fn RtlAppendUnicodeStringToString(
    dest: *mut UnicodeString,
    src: *const UnicodeString,
) -> i32 {
    let (dest, src) = unsafe { (&mut *dest, &*src) };
    if state(|s| s.fail) == 3 || src.length > dest.maximum_length - dest.length {
        return -1;
    }
    unsafe {
        ptr::copy_nonoverlapping(
            src.buffer,
            dest.buffer.add(usize::from(dest.length / 2)),
            usize::from(src.length / 2),
        )
    }
    dest.length += src.length;
    0
}
#[unsafe(no_mangle)]
unsafe extern "system" fn ZwCreateFile(
    out: *mut Handle,
    access: u32,
    attrs: *mut ObjectAttributes,
    _: *mut IoStatusBlock,
    size: *const i64,
    flags: u32,
    share: u32,
    disposition: u32,
    options: u32,
    ea: Pvoid,
    n: u32,
) -> i32 {
    if access & crate::nt::GENERIC_WRITE != 0 {
        return 0xc0000022u32 as i32;
    }
    let a = unsafe { &*attrs };
    let name = unsafe { &*a.object_name };
    let path = String::from_utf16_lossy(unsafe {
        core::slice::from_raw_parts(name.buffer, usize::from(name.length / 2))
    });
    let bit = if path.contains("ucodes_") {
        4
    } else if path.contains("gsp_log_") {
        2
    } else {
        1
    };
    state(|s| {
        s.bad_args |= (
            access,
            a.length,
            a.attributes,
            flags,
            share,
            disposition,
            options,
        ) != (0x80000000, 48, 0x280, 128, 0, 1, 0x50)
            || !a.root_directory.is_null()
            || !size.is_null()
            || !ea.is_null()
            || n != 0;
        if s.gm200_fixture {
            let index = s.opens.len();
            let Some((name, len)) = GM200_PACKAGE_COMPONENTS.get(index) else {
                s.bad_args = true;
                return -1;
            };
            s.bad_args |= path != std::format!(r"\DriverStore\A\{}", name.to_str().unwrap());
            s.eof = i64::from(*len) - i64::from(s.gm200_short == Some(index));
            s.opens.push(path);
            if s.gm200_missing == Some(index) {
                return -1;
            }
            unsafe { out.write(FILE as Handle) };
            return 0;
        }
        s.opens.push(path);
        if s.missing & bit != 0 {
            return -1;
        }
        unsafe { out.write(FILE as Handle) }
        0
    })
}
#[unsafe(no_mangle)]
unsafe extern "system" fn ZwQueryInformationFile(
    h: Handle,
    ios: *mut IoStatusBlock,
    p: Pvoid,
    n: u32,
    class: u32,
) -> i32 {
    state(|s| {
        s.bad_args |= (h as usize, n, class) != (FILE, 24, 5);
        unsafe { (*p.cast::<FileStandardInformation>()).end_of_file = s.eof };
        if s.fail == 4 {
            -1
        } else if s.exact_fixture {
            unsafe {
                (*ios).information = n as usize;
                (*ios).status = 0;
            }
            0
        } else {
            1
        }
    })
}
#[unsafe(no_mangle)]
unsafe extern "system" fn ZwReadFile(
    h: Handle,
    e: Handle,
    a: Pvoid,
    c: Pvoid,
    ios: *mut IoStatusBlock,
    buf: Pvoid,
    n: u32,
    off: *const i64,
    key: *const u32,
) -> i32 {
    state(|s| {
        s.bad_args |= h as usize != FILE
            || !e.is_null()
            || !a.is_null()
            || !c.is_null()
            || !off.is_null()
            || !key.is_null()
            || i64::from(n) != s.eof;
        s.reads += 1;
        if s.fail == 5 {
            return -1;
        }
        if s.exact_fixture {
            let reported = s.reported_read.unwrap_or(n as usize);
            unsafe {
                (*ios).information = reported;
                (*ios).status = 0;
                if let Some(real)=s.gm200_real.as_ref() {
                    let source=&real[s.opens.len()-1];
                    assert_eq!(source.len(),n as usize);
                    ptr::copy_nonoverlapping(source.as_ptr(),buf.cast::<u8>(),reported.min(n as usize));
                } else {
                    buf.write_bytes(0x5a, reported.min(n as usize));
                }
            }
            return s.read_status;
        }
        unsafe {
            (*ios).information = (n / 2) as usize;
            buf.write_bytes(0x5a, (n / 2) as usize);
        }
        1
    })
}
pub(crate) fn close_file(h: Handle) -> bool {
    if h as usize != FILE {
        return false;
    }
    state(|s| s.closes += 1);
    true
}

#[test]
fn owner_keeps_eof_and_releases_partial_loads() {
    let before = host::pool_balance();
    for missing in 0..8 {
        for tolerant in [false, true] {
            reset(missing, 0, 257);
            let result = acquire(FirmwarePolicy {
                tolerate_missing: tolerant,
                ..POLICY
            });
            let required = missing & 5 == 0;
            let prepared = missing & 1 == 0 && (required || tolerant);
            state(|s| {
                assert_eq!(
                    &s.opens[..2],
                    &[
                        r"\DriverStore\A\gsp_ga10x.bin",
                        r"\DriverStore\A\ucodes_ga10x.bin"
                    ]
                );
                assert_eq!(s.opens.len(), 2 + usize::from(prepared));
                if prepared {
                    assert_eq!(s.opens[2], r"\DriverStore\A\gsp_log_ga10x.bin")
                }
                assert_eq!(s.closes, s.reads);
            });
            if !required && !tolerant {
                assert_eq!(result.err(), Some(NvStatus(0x42)));
            } else {
                let files = result.unwrap();
                assert_eq!(files.prepared(), prepared);
                assert_eq!(files.log.is_some(), prepared && missing & 2 == 0);
                assert_eq!(files.ucode.is_some(), missing & 4 == 0);
                assert_eq!(state(|s| s.strings), 1);
                for f in [&files.primary, &files.log, &files.ucode]
                    .into_iter()
                    .flatten()
                {
                    assert_eq!(f.as_slice().len(), 257);
                    assert_eq!(f.as_slice()[..128], [0x5a; 128]);
                    assert_eq!(f.as_slice()[128..], [0; 129]);
                }
            }
            check_done(before);
        }
    }
}
#[test]
fn file_pool_and_service_failures_release_all_owners() {
    let before = host::pool_balance();
    for n in 1..=6 {
        reset(0, 0, 65);
        host::fail_allocation(n);
        let result = acquire(POLICY);
        host::fail_allocation(0);
        if n <= 4 {
            assert_eq!(result.err(), Some(MISSING));
        } else {
            let files = result.unwrap();
            assert!(files.prepared() && files.ucode.is_some() && files.log.is_none());
        }
        check_done(before);
    }
    for fail in 1..=5 {
        reset(0, fail, 257);
        assert_eq!(acquire(POLICY).err(), Some(MISSING));
        assert_eq!(state(|s| s.opens.len()), state(|s| s.closes));
        check_done(before);
    }
    for n in [-1, 0, 1_i64 << 32, i64::MAX] {
        reset(0, 0, n);
        assert_eq!(acquire(POLICY).err(), Some(MISSING));
        assert_eq!(state(|s| (s.reads, s.closes)), (0, 2));
        check_done(before);
    }
}
#[test]
fn dispatch_and_directory_edges() {
    let before = host::pool_balance();
    reset(0, 0, 7);
    let empty = acquire(FirmwarePolicy {
        prepare: false,
        ..POLICY
    })
    .unwrap();
    assert!(!empty.prepared());
    assert_eq!(state(|s| s.paths), 0);
    drop(empty);
    for (version, expected) in [
        (0x166, 1),
        (0x167, 2),
        (0x170, 3),
        (0x171, 4),
        (0x180, 6),
        (0x190, 5),
        (0x1aa, 8),
        (0x1ab, 11),
        (0x1ac, 11),
        (0x1ad, 8),
        (0x1b2, 9),
        (0x1ba, 9),
        (0x1bb, 12),
        (0x1c0, 10),
        (0x1d0, 0),
    ] {
        assert_eq!(variant(version << 20), expected);
    }
    for (input, expected) in [
        (r"\x", None),
        (r"ab\", None),
        (r"x\y", Some(r"x\")),
        (r"x\y\", Some(r"x\")),
        (r"x\y\z", Some(r"x\y\")),
    ] {
        let mut path = OwnedName(UnicodeString::empty());
        unsafe { string(&mut path.0, input) }
        assert_eq!(path.truncate_to_directory(), expected.is_some());
        let len = usize::from(path.0.length / 2);
        let out = unsafe { core::slice::from_raw_parts(path.0.buffer, len + 1) };
        assert_eq!(out[len], 0);
        assert_eq!(
            String::from_utf16_lossy(&out[..len]),
            expected.unwrap_or(input)
        );
    }
    reset(0, 0, 17);
    let files = acquire(FirmwarePolicy {
        boot42: 0x16600000,
        load_logs: false,
        ..POLICY
    })
    .unwrap();
    assert_eq!(
        state(|s| s.opens.clone()),
        [
            r"\DriverStore\A\gsp_tu10x.bin",
            r"\DriverStore\A\ucodes_tu10x.bin"
        ]
    );
    drop(files);
    check_done(before);
}

// StopDevice may request a diagnostic flush. The fixture has no writable files.
#[unsafe(no_mangle)]
unsafe extern "system" fn RtlInitUnicodeString(out: *mut UnicodeString, text: *const u16) {
    let mut count = 0usize;
    if !text.is_null() {
        while count < 32766 && unsafe { *text.add(count) } != 0 {
            count += 1;
        }
    }
    let bytes = (count * 2) as u16;
    unsafe {
        (*out).buffer = text.cast_mut();
        (*out).length = bytes;
        (*out).maximum_length = if text.is_null() { 0 } else { bytes + 2 };
    }
}

#[unsafe(no_mangle)]
unsafe extern "system" fn ZwFlushBuffersFile(_: Handle, _: *mut IoStatusBlock) -> i32 {
    // The host fixture denies log writes, including the timeout log.
    0xc0000022u32 as i32
}

#[unsafe(no_mangle)]
unsafe extern "system" fn ZwWriteFile(
    _: Handle,
    _: Handle,
    _: Pvoid,
    _: Pvoid,
    _: *mut IoStatusBlock,
    _: Pvoid,
    _: u32,
    _: *const i64,
    _: *const u32,
) -> i32 {
    0xc0000022u32 as i32
}

#[test]
fn exact_firmware_component_refuses_short_or_oversized_reads_and_releases_owner() {
    let before = host::pool_balance();
    for (max, count, status, pass, reads) in [
        (64, None, 0, true, 1),
        (63, None, 0, false, 0),
        (64, Some(63), 0, false, 1),
        (64, Some(65), 0, false, 1),
        (64, None, 0x101, false, 1),
    ] {
        reset(0, 0, 64);
        state(|s| {
            s.exact_fixture = true;
            s.reported_read = count;
            s.read_status = status;
        });
        let mut path = OwnedName(UnicodeString::empty());
        unsafe { string(&mut path.0, r"\DriverStore\A\component.bin") };
        let result = unsafe { load_exact_firmware_file(&mut path.0, max) };
        assert_eq!(result.is_ok(), pass);
        if let Ok(image) = result {
            assert_eq!(image.as_slice(), &[0x5a; 64]);
        }
        drop(path);
        assert_eq!(state(|s| (s.opens.len(), s.closes, s.reads)), (1, 1, reads));
        check_done(before);
    }
    reset(0, 0, 64);
    let mut path = OwnedName(UnicodeString::empty());
    unsafe { string(&mut path.0, r"\DriverStore\A\component.bin") };
    host::set_irql(2);
    assert_eq!(
        unsafe { load_exact_firmware_file(&mut path.0, 64) }.err(),
        Some(NtStatus::INVALID_PARAMETER)
    );
    host::set_irql(0);
    drop(path);
    assert_eq!(state(|s| s.opens.len()), 0);
    check_done(before);
}

#[test]
fn gm200_bundle_acquisition_owns_all_paths_and_releases_on_each_failure() {
    let before = host::pool_balance();
    for missing in 0..15 {
        reset(0, 0, 1);
        state(|s| {
            s.exact_fixture = true;
            s.gm200_fixture = true;
            s.gm200_missing = Some(missing);
        });
        let result = unsafe { inspect_driver_store_gm200(ptr::dangling_mut()) };
        assert!(matches!(result,Err(Gm200BundleReadError::Component{index,..}) if index==missing));
        assert_eq!(
            state(|s| (s.opens.len(), s.closes, s.reads)),
            (missing + 1, missing, missing)
        );
        check_done(before);
    }
    for short in 0..15 {
        reset(0, 0, 1);
        state(|s| {
            s.exact_fixture = true;
            s.gm200_fixture = true;
            s.gm200_short = Some(short);
        });
        let result = unsafe { inspect_driver_store_gm200(ptr::dangling_mut()) };
        assert!(
            matches!(result,Err(Gm200BundleReadError::Component{index,status:NtStatus::REVISION_MISMATCH}) if index==short)
        );
        assert_eq!(
            state(|s| (s.opens.len(), s.closes, s.reads)),
            (short + 1, short + 1, short + 1)
        );
        check_done(before);
    }
    reset(0, 0, 1);
    state(|s| {
        s.exact_fixture = true;
        s.gm200_fixture = true;
    });
    // The mock bytes are deliberately not genuine firmware: after the exact
    // complete acquisition, content geometry must still fail and release all.
    assert!(matches!(
        unsafe { inspect_driver_store_gm200(ptr::dangling_mut()) },
        Err(Gm200BundleReadError::Geometry(_))
    ));
    assert_eq!(state(|s| (s.opens.len(), s.closes, s.reads)), (15, 15, 15));
    check_done(before);
    reset(0, 0, 1);
    host::set_irql(2);
    assert!(matches!(
        unsafe { inspect_driver_store_gm200(ptr::dangling_mut()) },
        Err(Gm200BundleReadError::Directory(NtStatus::INVALID_PARAMETER))
    ));
    host::set_irql(0);
    assert_eq!(state(|s| s.opens.len()), 0);
    check_done(before);
}


#[test]
fn gm200_owned_storage_releases_on_each_pool_failure() {
    let before = host::pool_balance();
    // One slot array, then one path and one image per component.
    for n in 1..=31 {
        reset(0, 0, 1);
        state(|s| { s.exact_fixture = true; s.gm200_fixture = true; });
        host::fail_allocation(n);
        let result = unsafe { acquire_driver_store_gm200(ptr::dangling_mut()) };
        host::fail_allocation(0);
        if n == 1 {
            assert!(matches!(result, Err(Gm200BundleReadError::Directory(NtStatus::INSUFFICIENT_RESOURCES))));
        } else {
            assert!(matches!(result, Err(Gm200BundleReadError::Component { index, .. }) if index == (n - 2) / 2));
        }
        assert_eq!(state(|s| s.opens.len()), state(|s| s.closes));
        check_done(before);
    }
}

#[test]
fn gm200_exact_acquisition_refuses_passive_with_special_apcs_disabled() {
    let before=host::pool_balance();
    reset(0,0,64);
    let mut path=OwnedName(UnicodeString::empty());
    unsafe{string(&mut path.0,r"\DriverStore\A\component.bin")};
    host::set_all_apcs_disabled(true);
    let single=unsafe{load_exact_firmware_file(&mut path.0,64)};
    let bundle=unsafe{inspect_driver_store_gm200(ptr::dangling_mut())};
    host::set_all_apcs_disabled(false);
    assert_eq!(single.err(),Some(NtStatus::INVALID_PARAMETER));
    assert!(matches!(bundle,Err(Gm200BundleReadError::Directory(NtStatus::INVALID_PARAMETER))));
    assert_eq!(state(|s|(s.paths,s.opens.len(),s.reads,s.closes)),(0,0,0,0));
    drop(path);check_done(before);
}

#[test]
fn gm200_driver_registration_rundown_preserves_reader_until_last_close() {
    let registration=gm200_registration::Registration::new();
    assert!(registration.acquire().is_none());
    assert!(!unsafe{registration.publish(ptr::null_mut())});
    assert!(registration.acquire().is_none());
    assert!(unsafe{registration.publish(ptr::dangling_mut())});
    assert!(!unsafe{registration.publish(ptr::dangling_mut())});
    host::set_all_apcs_disabled(true);
    let rejected=registration.acquire().is_none();
    host::set_all_apcs_disabled(false);
    assert!(rejected);
    assert_eq!(host::critical_depth(),0);
    let before=host::pool_balance();
    let lease=registration.acquire().unwrap();
    assert_eq!(host::critical_depth(),1);
    assert_eq!(unsafe{KeAreAllApcsDisabled()},0);
    reset(0,0,1);
    state(|s|{s.exact_fixture=true;s.gm200_fixture=true;});
    std::thread::scope(|scope|{
        let (tx,rx)=std::sync::mpsc::channel();
        let r=&registration;
        scope.spawn(move|| {unsafe{r.unpublish()};tx.send(()).unwrap();});
        // Observe that unpublish has stopped new acquires before confirming it
        // cannot complete while the original read-side lease is alive.
        let mut closed=false;
        for _ in 0..100000 {
            if registration.acquire().is_none(){closed=true;break;}
            std::thread::yield_now();
        }
        assert!(closed);
        assert!(rx.try_recv().is_err());
        let result=unsafe{inspect_driver_store_gm200(lease.driver())};
        assert!(matches!(result,Err(Gm200BundleReadError::Geometry(_))));
        assert_eq!(state(|s|(s.opens.len(),s.closes,s.reads)),(15,15,15));
        check_done(before);
        assert!(rx.try_recv().is_err());
        drop(lease);
        rx.recv_timeout(std::time::Duration::from_secs(2)).unwrap();
    });
    assert_eq!(host::critical_depth(),0);
    assert!(registration.acquire().is_none());
    assert!(!unsafe{registration.publish(ptr::dangling_mut())});
}


/// Opt-in external-fixture witness: genuine package bytes are not embedded in
/// or redistributed with the test binary. Run only with the actual input set.
#[test]
#[ignore = "requires operator-provided genuine GM200 firmware directory"]
fn gm200_genuine_bundle_passes_windows_acquisition_and_retains_owned_bytes() {
    let root=std::env::var_os("GM200_TEST_FIRMWARE_DIR").expect("firmware root");
    let root=std::path::PathBuf::from(root);
    let mut actual=Vec::new();
    for (name,expected) in GM200_PACKAGE_COMPONENTS {
        let relative=name.to_str().unwrap().replace('\\',"/");
        let bytes=std::fs::read(root.join(relative)).expect("genuine component");
        assert_eq!(bytes.len(),expected as usize);
        actual.push(bytes);
    }
    let before=host::pool_balance();
    let registration=gm200_registration::Registration::new();
    assert!(unsafe {registration.publish(ptr::dangling_mut())});
    let lease=registration.acquire().unwrap();
    reset(0,0,1);
    state(|s|{s.exact_fixture=true;s.gm200_fixture=true;s.gm200_real=Some(actual.clone());});
    let bundle=unsafe {acquire_driver_store_gm200(lease.driver())}.unwrap();
    assert_eq!(state(|s|(s.opens.len(),s.closes,s.reads)),(15,15,15));
    assert_eq!(host::pool_balance(),before+16);
    for (i,expected) in actual.iter().enumerate(){assert_eq!(bundle.component(i),Some(expected.as_slice()));}
    assert_eq!(bundle.geometry().footprint.reserved_bytes,262144);
    assert_eq!(bundle.geometry().method_records,1350);
    // Deliberately fail each of two allocations while the original owned
    // source remains live. Neither failure may leak or release that source.
    for n in 1..=2 {
        host::fail_allocation(n);
        let result = bundle.prepare_graphics_images();
        host::fail_allocation(0);
        assert!(matches!(result, Err(NtStatus::INSUFFICIENT_RESOURCES)));
        assert_eq!(host::pool_balance(), before + 16);
    }
    let images = bundle.prepare_graphics_images().unwrap();
    assert_eq!(host::pool_balance(), before + 18);
    let g = bundle.geometry().graphics;
    for (image, i, shape) in [
        (images.fecs.as_slice(), 3, g.fecs),
        (images.gpccs.as_slice(), 7, g.gpccs),
    ] {
        let code = shape.boot_bytes as usize;
        let data = code + shape.instruction_padded_bytes as usize;
        let offset = u32::from_le_bytes(actual[i][16..20].try_into().unwrap()) as usize;
        assert_eq!(image[..code], actual[i][offset..offset + code]);
        assert_eq!(image[code..code + actual[i+1].len()], actual[i+1]);
        assert!(image[code + actual[i+1].len()..data].iter().all(|&x| x == 0));
        assert_eq!(image[data..data + actual[i+2].len()], actual[i+2]);
        assert!(image[data + actual[i+2].len()..].iter().all(|&x| x == 0));
    }
    drop(images);
    assert_eq!(host::pool_balance(), before + 16);
    assert_eq!(state(|s| (s.opens.len(), s.closes, s.reads)), (15, 15, 15));
    drop(bundle);check_done(before);
    // Exercise the integrated CPU preparation API, not merely two isolated
    // owners. All fifteen originals and two images survive as a single token.
    reset(0,0,1);
    state(|s|{s.exact_fixture=true;s.gm200_fixture=true;s.gm200_real=Some(actual.clone());});
    let prepared = unsafe { prepare_driver_store_gm200(lease.driver()) }.unwrap();
    assert_eq!(host::pool_balance(), before+18);
    assert_eq!(state(|s|(s.opens.len(),s.closes,s.reads)),(15,15,15));
    assert_eq!(prepared.geometry().graphics, g);
    assert_eq!(prepared.graphics_images().0.len(),18688);
    assert_eq!(prepared.graphics_images().1.len(),12544);
    for (i,bytes) in actual.iter().enumerate() { assert_eq!(prepared.component(i),Some(bytes.as_slice())); }
    drop(prepared);check_done(before);
    // Acquisition uses 31 allocations. Fail each of the two immediately
    // following image allocations and require cleanup of the whole bundle.
    for n in 32..=33 {
        reset(0,0,1);
        state(|s|{s.exact_fixture=true;s.gm200_fixture=true;s.gm200_real=Some(actual.clone());});
        host::fail_allocation(n);
        let outcome = unsafe { prepare_driver_store_gm200(lease.driver()) };
        host::fail_allocation(0);
        assert!(matches!(outcome,Err(Gm200BundleReadError::Preparation(NtStatus::INSUFFICIENT_RESOURCES))));
        assert_eq!(state(|s|(s.opens.len(),s.closes,s.reads)),(15,15,15));
        check_done(before);
    }
    drop(lease);unsafe{registration.unpublish()};
    assert!(registration.acquire().is_none());
}
