//! Cancel and PIT routing. Tokens are backend lifetimes, never indices
//! modulo a fixed pool. Readers hold the registry lock through the last
//! pointer/fd access. Retirement precedes munmap/close.
use super::{sys_getpid,sys_gettid,sys_tgkill,VmError,MAX_VCPUS};
use std::cell::Cell;
use std::collections::BTreeMap;
use std::sync::{Arc,Mutex,RwLock};
use std::sync::atomic::{AtomicU8,Ordering};

thread_local! {
    static CURRENT:Cell<Option<usize>>=const {Cell::new(None)};
    static TID:i32=unsafe{sys_gettid()};
}

#[derive(Default,Clone)]
pub(super) struct Runner(Arc<Mutex<i32>>);

impl Runner {
    // Serialize TID changes with signal delivery, but never hold a lock
    // across KVM_RUN. An idle vCPU must not retain an exited thread's TID.
    pub(super) fn run(&self,token:usize,exit:&AtomicU8,ioctl:impl FnOnce()->i64)->i64 {
        CURRENT.set(Some(token));
        {
            let mut tid=self.0.lock().unwrap();
            exit.store(0,Ordering::Release);
            *tid=TID.with(|tid|*tid);
        }
        let result=ioctl();
        *self.0.lock().unwrap()=0;
        result
    }
}

struct Target {
    exit:usize,
    runner:Runner,
}
struct Slot {
    fd:i32,
    handle:Option<u64>,
    cpus:[Option<Target>;MAX_VCPUS],
}
struct Registry {
    next:usize,
    slots:BTreeMap<usize,Slot>,
}

static REGISTRY:RwLock<Registry>=RwLock::new(Registry{next:0,slots:BTreeMap::new()});

pub(super) fn allocate(fd:i32)->Result<usize,VmError>{
    let mut r=REGISTRY.write().unwrap();
    let token=r.next.checked_add(1).ok_or(VmError::VmCreateFailed)?;
    r.next=token;
    r.slots.insert(token,Slot{fd,handle:None,cpus:std::array::from_fn(|_|None)});
    Ok(token)
}

pub(super) fn retire(token:usize){
    REGISTRY.write().unwrap().slots.remove(&token);
}

pub(crate) fn bind_handle(token:usize,handle:u64){
    if let Some(slot)=REGISTRY.write().unwrap().slots.get_mut(&token) {
        slot.handle=Some(handle);
    }
}

pub(super) fn with_fd<T>(token:usize,f:impl FnOnce(i32)->T)->Option<T>{
    let r=REGISTRY.read().unwrap();
    Some(f(r.slots.get(&token)?.fd))
}

pub(super) fn with_current<T>(f:impl FnOnce(i32)->T)->Option<T>{
    with_fd(CURRENT.get()?,f)
}

/// Safety: exit must stay mapped through detach or retire, whichever
/// comes first. The write lock drains readers before either returns.
pub(super) unsafe fn attach(token:usize,id:u32,exit:&AtomicU8,runner:Runner)->Result<(),VmError>{
    let mut r=REGISTRY.write().unwrap();
    let cpu=r.slots.get_mut(&token).and_then(|s|s.cpus.get_mut(id as usize))
        .ok_or(VmError::InvalidVcpuId)?;
    if cpu.is_some(){return Err(VmError::InvalidVcpuId);}
    *cpu=Some(Target{exit:exit as *const _ as usize,runner});
    Ok(())
}

pub(super) fn detach(token:usize,id:u32){
    let mut r=REGISTRY.write().unwrap();
    if let Some(target)=r.slots.get_mut(&token).and_then(|s|s.cpus.get_mut(id as usize)){
        *target=None;
    }
}

fn kick(slot:Option<&Slot>,id:u32)->i32{
    let Some(target)=slot.and_then(|s|s.cpus.get(id as usize)).and_then(Option::as_ref) else {return -1;};
    let tid=target.runner.0.lock().unwrap();
    // The registry read guard still protects the mapping.
    unsafe { (&*(target.exit as *const AtomicU8)).store(1,Ordering::Release); }
    if *tid>0 && unsafe{sys_tgkill(sys_getpid(),*tid,10)}<0 {return -1;}
    0
}

pub fn cancel_vcpu_kvm(token:usize,id:u32)->i32 {
    let r=REGISTRY.read().unwrap();
    kick(r.slots.get(&token),id)
}

pub(crate) fn cancel_handle(handle:u64,id:u32)->i32 {
    let r=REGISTRY.read().unwrap();
    kick(r.slots.values().find(|s|s.handle==Some(handle)),id)
}
