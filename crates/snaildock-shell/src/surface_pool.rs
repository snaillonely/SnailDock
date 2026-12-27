use std::collections::HashMap;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::Arc;

use anyhow::Result;
use snaildock_domain::{bucket_surface_dimension, SurfaceBackingKind, SurfaceSlotMeta};
use snaildock_sys::SharedPixelSurface;

pub const SWAPCHAIN_SLOT_COUNT: usize = 3;

static NEXT_MACH_TAG: AtomicU32 = AtomicU32::new(1);

pub struct WindowSwapchain {
    pub window_id: u64,
    pub logical_width: f32,
    pub logical_height: f32,
    pub scale_factor: f32,
    pub bucket_width: u32,
    pub bucket_height: u32,
    pub slots: Vec<Arc<SharedPixelSurface>>,
    pub slot_tags: Vec<u32>,
    /// Monotonic generation incremented on every swapchain allocation/reallocation (R05).
    pub surface_generation: u64,
    pub last_presented_slot: Option<u8>,
    pub last_presented_frame_seq: u64,
}

impl WindowSwapchain {
    pub fn allocate(
        window_id: u64,
        logical_width: f32,
        logical_height: f32,
        scale_factor: f32,
        prefer_iosurface: bool,
    ) -> Result<Self> {
        let bw = bucket_surface_dimension(logical_width, scale_factor);
        let bh = bucket_surface_dimension(logical_height, scale_factor);
        let mut slots = Vec::with_capacity(SWAPCHAIN_SLOT_COUNT);
        let mut slot_tags = Vec::with_capacity(SWAPCHAIN_SLOT_COUNT);
        for _ in 0..SWAPCHAIN_SLOT_COUNT {
            let surf = SharedPixelSurface::allocate(bw, bh, prefer_iosurface)?;
            slots.push(Arc::new(surf));
            slot_tags.push(NEXT_MACH_TAG.fetch_add(1, Ordering::Relaxed));
        }
        Ok(Self {
            window_id,
            logical_width,
            logical_height,
            scale_factor,
            bucket_width: bw,
            bucket_height: bh,
            slots,
            slot_tags,
            surface_generation: 1,
            last_presented_slot: None,
            last_presented_frame_seq: 0,
        })
    }

    pub fn backing_kind(&self) -> SurfaceBackingKind {
        self.slots
            .first()
            .map(|s| s.backing_kind())
            .unwrap_or(SurfaceBackingKind::ShmFd)
    }

    pub fn slot_metas(&self) -> Vec<SurfaceSlotMeta> {
        self.slots
            .iter()
            .enumerate()
            .map(|(i, s)| SurfaceSlotMeta {
                slot_index: i as u8,
                mach_tag: self.slot_tags[i],
                bucket_width: s.width(),
                bucket_height: s.height(),
            })
            .collect()
    }

    /// Re-allocate bucketed surfaces ONLY if the new physical dimensions cross a 128px bucket
    /// boundary (cutting ~95% of cross-process surface allocations during 120Hz live resize).
    pub fn update_size(
        &mut self,
        logical_width: f32,
        logical_height: f32,
        scale_factor: f32,
        prefer_iosurface: bool,
    ) -> Result<bool> {
        self.logical_width = logical_width;
        self.logical_height = logical_height;
        self.scale_factor = scale_factor;
        let next_bw = bucket_surface_dimension(logical_width, scale_factor);
        let next_bh = bucket_surface_dimension(logical_height, scale_factor);
        if next_bw == self.bucket_width && next_bh == self.bucket_height {
            return Ok(false);
        }
        let mut new_slots = Vec::with_capacity(SWAPCHAIN_SLOT_COUNT);
        let mut new_tags = Vec::with_capacity(SWAPCHAIN_SLOT_COUNT);
        for _ in 0..SWAPCHAIN_SLOT_COUNT {
            let surf = SharedPixelSurface::allocate(next_bw, next_bh, prefer_iosurface)?;
            new_slots.push(Arc::new(surf));
            new_tags.push(NEXT_MACH_TAG.fetch_add(1, Ordering::Relaxed));
        }
        self.bucket_width = next_bw;
        self.bucket_height = next_bh;
        self.slots = new_slots;
        self.slot_tags = new_tags;
        self.surface_generation = self.surface_generation.saturating_add(1);
        self.last_presented_slot = None;
        Ok(true)
    }

    pub fn surface_for_slot(&self, slot_index: u8) -> Option<Arc<SharedPixelSurface>> {
        self.slots.get(slot_index as usize).cloned()
    }
}

/// Holds independent swapchains per `(worker_id, window_id)` so a Shadow candidate Worker v2
/// renders into its own isolated GPU surfaces while Active Worker v1 continues presenting at 120Hz.
#[derive(Default)]
pub struct WorkerSurfacePool {
    by_worker: HashMap<u64, HashMap<u64, WindowSwapchain>>,
}

impl WorkerSurfacePool {
    pub fn allocate_window(
        &mut self,
        worker_id: u64,
        window_id: u64,
        logical_width: f32,
        logical_height: f32,
        scale_factor: f32,
        prefer_iosurface: bool,
    ) -> Result<&WindowSwapchain> {
        let sc = WindowSwapchain::allocate(
            window_id,
            logical_width,
            logical_height,
            scale_factor,
            prefer_iosurface,
        )?;
        let map = self.by_worker.entry(worker_id).or_default();
        map.insert(window_id, sc);
        Ok(map.get(&window_id).unwrap())
    }

    pub fn get(&self, worker_id: u64, window_id: u64) -> Option<&WindowSwapchain> {
        self.by_worker.get(&worker_id)?.get(&window_id)
    }

    pub fn get_mut(&mut self, worker_id: u64, window_id: u64) -> Option<&mut WindowSwapchain> {
        self.by_worker.get_mut(&worker_id)?.get_mut(&window_id)
    }

    pub fn remove_window_all_workers(&mut self, window_id: u64) {
        for map in self.by_worker.values_mut() {
            map.remove(&window_id);
        }
    }

    pub fn drop_worker(&mut self, worker_id: u64) {
        self.by_worker.remove(&worker_id);
    }

    pub fn active_surface_count(&self) -> usize {
        self.by_worker
            .values()
            .flat_map(|m| m.values())
            .map(|sc| sc.slots.len())
            .sum()
    }
}
