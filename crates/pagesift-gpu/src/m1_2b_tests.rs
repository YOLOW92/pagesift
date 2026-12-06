use crate::{
    GpuInfo, device_count_with_budget, fits_vram_budget, gpu_allowed_by_budget, open_with_budget,
    probe_with_budget, spawn_worker_with_budget,
};

#[test]
fn zero_vram_budget_forbids_gpu_without_loading_cuda_driver() {
    assert!(!gpu_allowed_by_budget(0));
    assert!(gpu_allowed_by_budget(1));
    assert_eq!(device_count_with_budget(0), 0);
    assert!(probe_with_budget(0, 0).is_err());
    assert!(open_with_budget(0, 0).is_err());
    assert!(spawn_worker_with_budget(0, 0).is_err());
}

#[test]
fn fits_vram_budget_enforces_both_cap_and_free_vram() {
    let info = GpuInfo {
        index: 0,
        name: "Mock GPU".to_owned(),
        compute_capability: (8, 0),
        memory_total: 8 << 30,
        memory_free: 2 << 30,
        driver_version: None,
        cuda_version: (12, 4),
        ptx: "sm_80",
    };
    assert!(!fits_vram_budget(&info, 1 << 20, 0));
    assert!(fits_vram_budget(&info, 512 << 20, 1 << 30));
    assert!(!fits_vram_budget(&info, 1536 << 20, 1 << 30));
    assert!(!fits_vram_budget(&info, 3 << 30, 4 << 30));
}
