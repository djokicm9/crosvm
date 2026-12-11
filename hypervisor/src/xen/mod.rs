// Copyright 2020 The ChromiumOS Authors
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#[cfg(target_arch = "x86_64")]
mod x86_64;
#[cfg(target_arch = "aarch64")]
mod aarch64;
pub mod xen_sys;
use xen_sys::*;
mod guest_memory;
pub use guest_memory::XenGuestMemory;
pub use guest_memory::XenGuestMemoryRegion;

use std::cmp::Reverse;
use std::collections::BTreeMap;
use std::collections::BinaryHeap;
use std::fs::File;
use std::sync::Arc;

use base::errno_result;
use base::AsRawDescriptor;
use base::Event;
use base::FromRawDescriptor;
use base::MappedRegion;
use base::MemoryMapping;
use base::Protection;
use base::RawDescriptor;
use base::Result;
use base::SafeDescriptor;

use sync::Mutex;
use vm_memory::GuestAddress;
use vm_memory::GuestMemory;

use crate::BalloonEvent;
use crate::ClockState;
use crate::Config;
use crate::Datamatch;
use crate::DeviceKind;
use crate::Hypervisor;
use crate::HypervisorCap;
use crate::HypervisorKind;
use crate::IoEventAddress;
use crate::IoParams;
use crate::MemCacheType;
use crate::MemSlot;
use crate::Vcpu;
use crate::VcpuExit;
use crate::VcpuSignalHandle;
use crate::VcpuSignalHandleInner;
use crate::Vm;
use crate::VmCap;
use std::ptr::NonNull;
use std::os::raw::c_void;
use base::info;

// NOTE: This function is part of Xen memory.h API, should be generated via
// C API bindings. However, bindgen seems to have limitation with generating
// function like macros, therefore defined this function locally
#[inline]
pub const fn XENMEM_resource_ioreq_server_frame_ioreq(n: u64) -> u64 {
    1 + n
}

pub struct XenIoreqMapping {
    resource: NonNull<xenforeignmemory_resource_handle>,
    addr: NonNull<shared_iopage_t>,
}

unsafe impl Send for XenIoreqMapping {}
unsafe impl Sync for XenIoreqMapping {}

pub struct XenIoreqServer {
    domid: domid_t,
    server_id: ioservid_t,
    mapping: Option<XenIoreqMapping>,
    evtchn_ports: Vec<evtchn_port_t>,
}

impl XenIoreqServer {
    pub fn new(xen: &Xen, domid: domid_t) -> Result<Self> {
        let mut server_id: ioservid_t = 0;

        let ret = unsafe {
            xendevicemodel_create_ioreq_server(
                xen.xdh.as_ptr(),
                domid,
                HVM_IOREQSRV_BUFIOREQ_OFF as i32,
                &mut server_id,
            )
        };

        if ret < 0 {
            return Err(base::Error::new(libc::EIO));
        }

        Ok(Self {
            domid,
            server_id,
            evtchn_ports: Vec::new(),
            mapping: None,
        })
    }

    pub fn enable(&self, xen: &Xen) -> Result<()> {
        let rc = unsafe {
            xendevicemodel_set_ioreq_server_state(
                xen.xdh.as_ptr(),
                self.domid,
                self.server_id,
                1,
            )
        };

        if rc != 0 {
            return Err(std::io::Error::last_os_error().into());
        }

        Ok(())
    }

    pub fn bind_vcpu_event_channels(
        &mut self,
        xen: &Xen,
        nr_vcpus: u32,
    ) -> Result<()> {
        let mapping = self.mapping.as_ref()
            .ok_or_else(|| base::Error::new(libc::EINVAL))?;

        for i in 0..nr_vcpus {
            let port = unsafe {
                mapping.addr.as_ref().vcpu_ioreq[i as usize].vp_eport
            };

            let local_port = unsafe {
                xenevtchn_bind_interdomain(
                    xen.xeh.as_ptr(),
                    self.domid as u32,
                    port,
                )
            };

            if local_port < 0 {
                return Err(std::io::Error::last_os_error().into());
            }

            self.evtchn_ports.push(local_port as evtchn_port_t);
        }

        Ok(())
    }

    pub fn set_mapping(&mut self, mapping: XenIoreqMapping) {
        self.mapping = Some(mapping);
    }

    pub fn register_mmio_range(
        &self,
        xen: &Xen,
        base: u64,
        size: u64,
    ) -> Result<()> {
        if size == 0 {
            return Err(base::Error::new(libc::EINVAL));
        }

        let end = base
            .checked_add(size - 1)
            .ok_or_else(|| base::Error::new(libc::EINVAL))?;

        let ret = unsafe {
            xendevicemodel_map_io_range_to_ioreq_server(
                xen.xdh.as_ptr(),
                self.domid,
                self.server_id,
                1, // MMIO
                base,
                end,
            )
        };

        if ret < 0 {
            return Err(base::Error::new(libc::EIO));
        }

        Ok(())
    }

    pub fn run_event_loop<F>(
        &mut self,
        xen: &Xen,
        irq_events: &[(RawDescriptor, u32)],
        mut handle_ioreq: F,
    ) -> anyhow::Result<()>
    where
        F: FnMut(&mut ioreq) -> anyhow::Result<()>
    {
        // First FD is the Xen event channel.
        // Remaining FDs are virtio IRQ eventfds.
        let mut fds = Vec::with_capacity(1 + irq_events.len());

        fds.push(libc::pollfd {
            fd: xen.event_channel_fd(),
            events: libc::POLLIN,
            revents: 0,
        });

        for (irq_fd, _) in irq_events {
            fds.push(libc::pollfd {
                fd: *irq_fd,
                events: libc::POLLIN,
                revents: 0,
            });
        }

        loop {
            info!("Running Xen IOREQ server event processing...");
            // Wait for a notification from Xen.

            let ret = unsafe {
                libc::poll(
                    fds.as_mut_ptr(),
                    fds.len() as libc::nfds_t,
                    -1,
                )
            };

            if ret < 0 {
                let err = std::io::Error::last_os_error();

                if err.kind() == std::io::ErrorKind::Interrupted {
                    continue;
                }

                return Err(err.into());
            }

            // Handle virtio interrupts.
            for (index, (irq_fd, guest_irq)) in irq_events.iter().enumerate() {
                let fd_index = index + 1;

                if fds[fd_index].revents & libc::POLLIN != 0 {
                    let mut count: u64 = 0;

                    info!(
                        "Virtio IRQ eventfd readable: irq={}",
                        guest_irq
                    );

                    let ret = unsafe {
                        libc::read(
                            *irq_fd,
                            &mut count as *mut u64 as *mut libc::c_void,
                            std::mem::size_of::<u64>(),
                        )
                    };

                    if ret != std::mem::size_of::<u64>() as isize {
                        return Err(std::io::Error::last_os_error().into());
                    }

                    info!(
                        "Injecting virtio IRQ: domid={}, irq={}",
                        self.domid,
                        guest_irq
                    );

                    xen.set_irq_level(self.domid, *guest_irq, 1)?;
                }
            }

            // Handle Xen IOREQ notification.
            if fds[0].revents & libc::POLLIN != 0 {

                let port = xen.wait_event_channel()?;

                info!(
                    "Received event-channel notification: port={}, bound ports={:?}",
                    port, self.evtchn_ports
                );

                // Find the vCPU associated with this local event-channel port.
                let vcpu_id = self
                    .evtchn_ports
                    .iter()
                    .position(|&p| p == port)
                    .ok_or_else(|| base::Error::new(libc::EINVAL))?;

                // Get the corresponding IOREQ entry from the shared page.
                let ioreq = self.get_vcpu_ioreq_mut(vcpu_id)?;

                info!(
                    "IOREQ received: vcpu={}, port={}, state={}, expected_ready={}",
                    vcpu_id,
                    port,
                    ioreq.state(),
                    STATE_IOREQ_READY
                );

                // Xen should have submitted a request.
                if ioreq.state() != STATE_IOREQ_READY as u8 {
                    xen.unmask_event_channel(port)?;
                    continue;
                }

                // Mark the request as being processed.
                ioreq.set_state(STATE_IOREQ_INPROCESS as u8);

                // Delegate MMIO handling to crosvm.
                handle_ioreq(ioreq)?;

                ioreq.set_state(STATE_IORESP_READY as u8);

                // Notify Xen that the response is ready.
                xen.notify_event_channel(port)?;

                // Allow subsequent notifications on this event channel.
                xen.unmask_event_channel(port)?;
            }

            for fd in &mut fds {
                fd.revents = 0;
            }
        }
    }

    fn get_vcpu_ioreq_mut(&mut self, vcpu_id: usize) -> Result<&mut ioreq_t> {
        let mapping = self
            .mapping
            .as_mut()
            .ok_or_else(|| base::Error::new(libc::EINVAL))?;

        let shared_page = unsafe { mapping.addr.as_mut() };

        let ioreq = shared_page
            .vcpu_ioreq
            .get_mut(vcpu_id)
            .ok_or_else(|| base::Error::new(libc::EINVAL))?;

        Ok(ioreq)
    }
}

pub struct XenForeignMemoryHandle(NonNull<xenforeignmemory_handle>);

impl Drop for XenForeignMemoryHandle {
    fn drop(&mut self) {
        unsafe {
            xenforeignmemory_close(self.0.as_ptr());
        }
    }
}

pub struct XenMappingOwner {
    xfh: Arc<XenForeignMemoryHandle>,
    addr: NonNull<u8>,
    size: usize,
}

// SAFETY:
// The mapping address is only used for unmapping in Drop.
// The mapping remains alive as long as this owner is retained.
unsafe impl Send for XenMappingOwner {}
unsafe impl Sync for XenMappingOwner {}

impl XenMappingOwner {
    pub fn new(
        xfh: Arc<XenForeignMemoryHandle>,
        addr: NonNull<u8>,
        size: usize,
    ) -> Self {
        Self { xfh, addr, size }
    }
}

impl Drop for XenMappingOwner {
    fn drop(&mut self) {
        unsafe {
            xenforeignmemory_unmap(
                self.xfh.0.as_ptr(),
                self.addr.as_ptr().cast(),
                self.size,
            );
        }
    }
}

pub struct Xen {
    xch: NonNull<xc_interface>,
    xdh: NonNull<xendevicemodel_handle>,
    xfh: Arc<XenForeignMemoryHandle>,
    xeh: NonNull<xenevtchn_handle>,
}

// SAFETY: Xen owns the xc_interface handle and transfers its ownership
// when moved between threads. The handle is closed only when Xen is dropped.
unsafe impl Send for Xen {}
unsafe impl Sync for Xen {}

impl Xen {
    pub fn new() -> Result<Xen> {
        // SAFETY:
        // Passing null loggers is supported by xc_interface_open().
        // A null return value indicates failure.
        let xch = unsafe {
            xc_interface_open(
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                0,
            )
        };

        let xch = NonNull::new(xch)
            .ok_or_else(|| base::Error::new(libc::ENODEV))?;

        let xdh = unsafe {
            xendevicemodel_open(
                std::ptr::null_mut(),
                0,
            )
        };

        let xdh = NonNull::new(xdh)
            .ok_or_else(|| base::Error::new(libc::ENODEV))?;

        let xfh = unsafe {
            xenforeignmemory_open(
                std::ptr::null_mut(),
                0,
            )
        };

        let xfh = Arc::new(XenForeignMemoryHandle(
            NonNull::new(xfh)
                .ok_or_else(|| base::Error::new(libc::ENODEV))?,
        ));

        let xeh = unsafe {
            xenevtchn_open(
                std::ptr::null_mut(),
                0,
            )
        };

        let xeh = NonNull::new(xeh)
            .ok_or_else(|| base::Error::new(libc::ENODEV))?;

        Ok(Xen { xch, xdh, xfh, xeh })
    }

    pub fn nr_vcpus(&self, domid: domid_t) -> Result<u32> {
        let mut nr_vcpus: u32 = 0;

        let rc = unsafe {
            xendevicemodel_nr_vcpus(
                self.xdh.as_ptr(),
                domid,
                &mut nr_vcpus,
            )
        };

        if rc < 0 {
            return Err(std::io::Error::last_os_error().into());
        }

        Ok(nr_vcpus)
    }

    pub fn map_ioreq_page(
        &self,
        domid: domid_t,
        ioreq_server: &XenIoreqServer,
    ) -> Result<XenIoreqMapping> {
        let mut addr: *mut c_void = std::ptr::null_mut();

        let resource = unsafe {
            xenforeignmemory_map_resource(
                self.xfh.0.as_ptr(),
                domid,
                XENMEM_resource_ioreq_server,
                ioreq_server.server_id as u32,
                XENMEM_resource_ioreq_server_frame_ioreq(0),
                1,
                &mut addr,
                libc::PROT_READ | libc::PROT_WRITE,
                0,
            )
        };

        let resource = NonNull::new(resource)
            .ok_or_else(std::io::Error::last_os_error)?;

        let addr = NonNull::new(addr.cast::<shared_iopage_t>())
            .ok_or_else(|| base::Error::new(libc::EINVAL))?;

        Ok(XenIoreqMapping { resource, addr })
    }

    pub fn wait_event_channel(&self) -> Result<evtchn_port_t> {
        let port = unsafe {
            xenevtchn_pending(self.xeh.as_ptr())
        };

        if port < 0 {
            let err = std::io::Error::last_os_error();
            info!("xenevtchn_pending() failed: {}", err);
            return Err(base::Error::new(
                err.raw_os_error().unwrap_or(libc::EIO)
            ));
        }

        Ok(port as evtchn_port_t)
    }

    pub fn unmask_event_channel(&self, port: evtchn_port_t) -> Result<()> {
        let ret = unsafe {
            xenevtchn_unmask(self.xeh.as_ptr(), port)
        };

        if ret < 0 {
            return Err(base::Error::new(libc::EIO));
        }

        Ok(())
    }

    pub fn notify_event_channel(&self, port: evtchn_port_t) -> Result<()> {
        let ret = unsafe {
            xenevtchn_notify(self.xeh.as_ptr(), port)
        };

        if ret < 0 {
            return Err(base::Error::new(libc::EIO));
        }

        Ok(())
    }

    pub fn foreign_memory_handle(&self) -> Arc<XenForeignMemoryHandle> {
        Arc::clone(&self.xfh)
    }

    pub fn set_irq_level(
        &self,
        domid: u16,
        irq: u32,
        level: u32,
    ) -> anyhow::Result<()> {
        let ret = unsafe {
            xendevicemodel_set_irq_level(
                self.xdh.as_ptr(),
                domid,
                irq,
                level,
            )
        };

        if ret < 0 {
            return Err(anyhow::anyhow!(
                "xendevicemodel_set_irq_level failed: {}",
                ret
            ));
        }

        Ok(())
    }

    pub fn event_channel_fd(&self) -> RawDescriptor {
        unsafe {
            xenevtchn_fd(self.xeh.as_ptr())
        }
    }
}

impl Drop for Xen {
    fn drop(&mut self) {
        // SAFETY:
        // xch was successfully returned by xc_interface_open()
        // and is owned by this Xen instance.
        unsafe {
            xenevtchn_close(self.xeh.as_ptr());
            xendevicemodel_close(self.xdh.as_ptr());
            xc_interface_close(self.xch.as_ptr());
        }
    }
}

impl Hypervisor for Xen {
    fn try_clone(&self) -> Result<Self> {
        Ok(Xen::new()?)
    }

    fn check_capability(&self, _cap: HypervisorCap) -> bool {
        /* TODO
        if let Ok(xen_cap) = KvmCap::try_from(cap) {
            // SAFETY:
            // this ioctl is safe because we know this kvm descriptor is valid,
            // and we are copying over the kvm capability (u32) as a c_ulong value.
            unsafe { ioctl_with_val(self, KVM_CHECK_EXTENSION, kvm_cap as c_ulong) == 1 }
        } else {
            // this capability cannot be converted on this platform, so return false
            false
        }*/
        true
    }
}

/// Storage for constant XEN driver caps
#[derive(Clone, Default)]
struct XenVmCaps {
}

/// A wrapper around creating and using a XEN VM.
pub struct XenVm {
    xen: Xen,
    // Keep before guest_mem and mem_regions: the VM fd must close before memory is unmapped.
    vm: SafeDescriptor,
}

impl XenVm {
    /// Constructs a new `XenVm` using the given `Xen` instance.
    pub fn new(xen: &Xen) -> Result<XenVm> {

        Ok(XenVm {vm: unsafe { SafeDescriptor::from_raw_descriptor(0) }, xen: xen.try_clone()?})
    }
}

impl Vm for XenVm {
    fn try_clone_descriptor(&self) -> Result<SafeDescriptor> {
        unimplemented!()
    }

    fn hypervisor_kind(&self) -> HypervisorKind {
        unimplemented!()
    }

    fn check_capability(&self, _c: VmCap) -> bool {
        true
    }

    fn get_guest_phys_addr_bits(&self) -> u8 {
        40
    }

    fn get_memory(&self) -> &GuestMemory {
        unimplemented!()
    }

    fn add_memory_region(
        &self,
        _guest_addr: GuestAddress,
        _mem_region: Box<dyn MappedRegion>,
        _read_only: bool,
        _log_dirty_pages: bool,
        _cache: MemCacheType,
    ) -> Result<MemSlot> {
        unimplemented!()
    }

    fn msync_memory_region(&self, _slot: MemSlot, _offset: usize, _size: usize) -> Result<()> {
        unimplemented!()
    }

    #[cfg(any(target_os = "android", target_os = "linux"))]
    fn madvise_pageout_memory_region(
        &self,
        _slot: MemSlot,
        _offset: usize,
        _size: usize,
    ) -> Result<()> {
        unimplemented!()
    }

    #[cfg(any(target_os = "android", target_os = "linux"))]
    fn madvise_remove_memory_region(
        &self,
        _slot: MemSlot,
        _offset: usize,
        _size: usize,
    ) -> Result<()> {
        unimplemented!()
    }

    fn remove_memory_region(&self, _slot: MemSlot) -> Result<Box<dyn MappedRegion>> {
        unimplemented!()
    }

    fn create_device(&self, _kind: DeviceKind) -> Result<SafeDescriptor> {
        unimplemented!()
    }

    fn get_dirty_log(&self, _slot: MemSlot, _dirty_log: &mut [u8]) -> Result<()> {
        unimplemented!()
    }

    fn register_ioevent(
        &self,
        _evt: Event,
        _addr: IoEventAddress,
        _datamatch: Datamatch,
    ) -> Result<()> {
        unimplemented!()
    }

    fn unregister_ioevent(
        &self,
        _evt: Event,
        _addr: IoEventAddress,
        _datamatch: Datamatch,
    ) -> Result<()> {
        unimplemented!()
    }

    fn handle_io_events(&self, _addr: IoEventAddress, _data: &[u8]) -> Result<()> {
        unimplemented!()
    }

    fn get_pvclock(&self) -> Result<ClockState> {
        unimplemented!()
    }

    fn set_pvclock(&self, _state: &ClockState) -> Result<()> {
        unimplemented!()
    }

    fn add_fd_mapping(
        &self,
        _slot: u32,
        _offset: usize,
        _size: usize,
        _fd: &dyn AsRawDescriptor,
        _fd_offset: u64,
        _prot: Protection,
    ) -> Result<()> {
        unimplemented!()
    }

    fn remove_mapping(&self, _slot: u32, _offset: usize, _size: usize) -> Result<()> {
        unimplemented!()
    }

    fn handle_balloon_event(&self, _event: BalloonEvent) -> Result<()> {
        unimplemented!()
    }

    fn enable_hypercalls(&self, _nr: u64, _count: usize) -> Result<()> {
        unimplemented!()
    }
}

impl AsRawDescriptor for XenVm {
    fn as_raw_descriptor(&self) -> RawDescriptor {
        self.vm.as_raw_descriptor()
    }
}

/// A wrapper around using a Xen Vcpu.
pub struct XenVcpu {
    #[cfg(target_arch = "x86_64")]
    xen: Xen,
    #[cfg(not(target_arch = "riscv64"))]
    vm: SafeDescriptor,
    vcpu: File,
    id: usize,
    cap_kvmclock_ctrl: bool,
    run_mmap: Arc<MemoryMapping>,
}

impl Vcpu for XenVcpu {
    fn run(&self) -> Result<VcpuExit> {
        unimplemented!()
    }

    fn id(&self) -> usize {
        unimplemented!()
    }

    fn set_immediate_exit(&self, _exit: bool) {
        unimplemented!()
    }

    #[cfg(any(target_os = "android", target_os = "linux"))]
    fn signal_handle(&self) -> VcpuSignalHandle {
        unimplemented!()
    }

    fn handle_mmio(
        &self,
        _handle_fn: &mut dyn FnMut(IoParams) -> Result<()>,
    ) -> Result<()> {
        unimplemented!()
    }

    fn handle_io(
        &self,
        _handle_fn: &mut dyn FnMut(IoParams),
    ) -> Result<()> {
        unimplemented!()
    }

    fn on_suspend(&self) -> Result<()> {
        unimplemented!()
    }

    unsafe fn enable_raw_capability(
        &self,
        _cap: u32,
        _args: &[u64; 4],
    ) -> Result<()> {
        unimplemented!()
    }
}

struct XenVcpuSignalHandle {
    run_mmap: Arc<MemoryMapping>,
}

#[cfg(any(target_os = "android", target_os = "linux"))]
impl VcpuSignalHandleInner for XenVcpu {
    fn signal_immediate_exit(&self) {
        unimplemented!()
    }
}


