use anyhow::{anyhow, Result};
use std::ptr::NonNull;
use super::Xen;
use super::xen_sys::*;

const PAGE_SIZE: u64 = 4096;
const PAGE_SHIFT: u32 = 12;

pub struct XenGuestMemoryRegion {
    guest_base: u64,
    size: u64,
    host_addr: NonNull<u8>,
}

impl XenGuestMemoryRegion {
    pub fn guest_base(&self) -> u64 {
        self.guest_base
    }

    pub fn size(&self) -> u64 {
        self.size
    }

    pub fn host_addr(&self) -> NonNull<u8> {
        self.host_addr
    }
}

pub struct XenGuestMemory<'a> {
    xen: &'a Xen,
    domid: u16,
    regions: Vec<XenGuestMemoryRegion>,
}

impl<'a> XenGuestMemory<'a> {
    pub fn new(xen: &'a Xen, domid: u16) -> Self {
        Self {
            xen,
            domid,
            regions: Vec::new(),
        }
    }

    pub fn map_guest_ram(
        &mut self,
        guest_base: u64,
        size: u64,
    ) -> Result<()> {
        // Calculate the number of guest pages and construct GFN array
        let first_gfn = guest_base >> PAGE_SHIFT;
        let nr_pages = size >> PAGE_SHIFT;
        let gfns: Vec<xen_pfn_t> = (0..nr_pages)
            .map(|i| (first_gfn + i) as xen_pfn_t)
            .collect();

        // Map guest frames
        let mapping = unsafe {
            xenforeignmemory_map(
                self.xen.xfh.0.as_ptr(),
                self.domid as u32,
                libc::PROT_READ | libc::PROT_WRITE,
                nr_pages as usize,
                gfns.as_ptr(),
                std::ptr::null_mut(),
            )
        };

        // Check and store the returned mapping.
        if mapping.is_null() {
            return Err(anyhow!("Failed to map guest RAM"));
        }

        let region = XenGuestMemoryRegion {
            guest_base,
            size,
            host_addr: NonNull::new(mapping.cast::<u8>())
                .ok_or_else(|| anyhow::anyhow!("Invalid guest RAM mapping"))?,
        };

        self.regions.push(region);

        // Return the region information.
        Ok(())
    }

    pub fn get_host_addr(&self, guest_addr: u64) -> Result<*mut u8> {
        for region in &self.regions {
            if guest_addr >= region.guest_base
                && guest_addr < region.guest_base + region.size
            {
                let offset = guest_addr - region.guest_base;

                return Ok(unsafe {
                    region.host_addr.as_ptr().add(offset as usize)
                });
            }
        }

        Err(anyhow!(
            "Guest address {:#x} is outside mapped RAM",
            guest_addr
        ))
    }

    pub fn regions(&self) -> &[XenGuestMemoryRegion] {
        &self.regions
    }
}