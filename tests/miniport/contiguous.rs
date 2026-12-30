use super::*;
use core::{cell::RefCell, ptr};
use std::{boxed::Box, vec::Vec};
const VERSION:u32=DXGKDDI_INTERFACE_VERSION_WDDM2_4;
const A:Handle=ptr::without_provenance_mut(16);
const H:Handle=ptr::without_provenance_mut(32);
struct Fixture { buffer: Box<[u8;4096]>, events: Vec<u8>, fail: bool, fail_alloc: bool, malformed: bool, valid: bool }
std::thread_local! { static STATE:RefCell<Fixture>=RefCell::new(Fixture {
    buffer: Box::new([0;4096]), events:Vec::new(), fail:false, fail_alloc:false, malformed:false, valid:true,
});}
unsafe extern "system" fn allocate(adapter:Handle,arg:*mut Allocate)->i32{
    let arg=unsafe{&mut *arg};
    STATE.with_borrow_mut(|s|{
        s.valid &= adapter==A && arg.bytes==4096 && arg.lowest==0 && arg.highest==0xfffff
            && arg.boundary==65536 && arg.cache==1 && arg.handle.is_null() && arg.memory.is_null();
        s.events.push(b'A'); if s.fail_alloc {return NtStatus::INVALID_PARAMETER.raw();} arg.handle=H;
        if !s.malformed {arg.memory=s.buffer.as_mut_ptr().cast();}
        0
    })
}
unsafe extern "system" fn free(adapter:Handle,arg:*const Free)->i32{
    STATE.with_borrow_mut(|s|{
        s.valid &= adapter==A && unsafe{(*arg).handle}==H;
        s.events.push(b'F');
        if s.fail {NtStatus::INVALID_PARAMETER.raw()}else{0}
    })
}
#[repr(C)]
struct FixtureTable {
    prefix:DxgkInterface, between:[Pvoid;26], alloc:Option<Request>, free:Option<Release>,
}
impl FixtureTable{
    fn new()->Self{
        let mut prefix=DxgkInterface::empty(); prefix.size=size_of::<Self>() as u32;
        prefix.version=VERSION; prefix.device_handle=A;
        Self{prefix,between:[null_mut();26],alloc:Some(allocate),free:Some(free)}
    }
}
#[test]
fn contiguous_requires_both_callbacks_and_negotiated_version(){
    let mut t=FixtureTable::new();
    assert_eq!(size_of::<FixtureTable>(),size_of::<Table>());
    assert!(unsafe{Callbacks::load(&t.prefix,VERSION)}.is_some());
    assert!(unsafe{Callbacks::load(&t.prefix,VERSION-1)}.is_none());
    t.prefix.size-=8; assert!(unsafe{Callbacks::load(&t.prefix,VERSION)}.is_none());
    t.prefix.size+=8; t.free=None; assert!(unsafe{Callbacks::load(&t.prefix,VERSION)}.is_none());
}
#[test]
fn contiguous_ownership_survives_failed_release_and_rejects_wrong_irql(){
    let t=FixtureTable::new();
    let c=unsafe{Callbacks::load(&t.prefix,VERSION)}.unwrap();
    STATE.with_borrow_mut(|s|{s.events.clear();s.fail=false;s.fail_alloc=false;s.malformed=false;s.valid=true;s.buffer.fill(0xCC);});
    let mut slot=Slot::new(c);
    crate::host::set_irql(2);
    assert!(unsafe{slot.allocate_cpu(4096,0,0xfffff,65536)}.is_err());
    crate::host::set_irql(0);
    assert!(unsafe{slot.allocate_cpu(4096,0,0xfffff,3)}.is_err());
    assert!(unsafe{slot.allocate_cpu(4096,0,0xfffff,65536)}.is_ok());
    assert!(slot.has_owner());
    assert!(slot.cpu_bytes().unwrap().iter().all(|&b|b==0));
    slot.cpu_bytes().unwrap().fill(0x5a);
    STATE.with_borrow(|s|assert!(s.buffer.iter().all(|&b|b==0x5a)));
    assert!(unsafe{slot.allocate_cpu(4096,0,0xfffff,65536)}.is_err());
    crate::host::set_irql(2);assert!(unsafe{slot.release()}.is_err());crate::host::set_irql(0);
    STATE.with_borrow_mut(|s|s.fail=true);
    assert!(unsafe{slot.release()}.is_err());assert!(slot.has_owner());assert!(slot.cpu_bytes().is_none());
    STATE.with_borrow_mut(|s|s.fail=false);
    assert!(unsafe{slot.release()}.is_ok());assert!(!slot.has_owner());
    assert!(unsafe{slot.release()}.is_ok());
    STATE.with_borrow_mut(|s|s.malformed=true);
    assert!(unsafe{slot.allocate_cpu(4096,0,0xfffff,65536)}.is_err());
    assert!(slot.has_owner());assert!(slot.cpu_bytes().is_none());assert!(unsafe{slot.release()}.is_ok());
    STATE.with_borrow_mut(|s|{s.malformed=false;s.fail_alloc=true;});
    assert!(unsafe{slot.allocate_cpu(4096,0,0xfffff,65536)}.is_err());
    assert!(!slot.has_owner());assert!(slot.cpu_bytes().is_none());
    STATE.with_borrow(|s|{assert!(s.valid);assert_eq!(s.events,b"AFFAFA");});
}
