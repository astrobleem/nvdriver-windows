//! Exercise the registered miniport implementations with synthetic inputs.
//! The matching driver under test supplies all of the callback bodies.
use super::*;
use core::ptr::{from_mut, null_mut};
use std::boxed::Box;

#[test]
fn contextless_blt_and_color_fill_fail_before_dma_setup() {
    let invalid_handle = 0xc000_0008u32 as i32;
    let mut dma = [0xfeed_faceu32; 128];
    for flags in [1u64, 2, 3, 0x41] {
        for size in [512, 0] {
            // DXGKARG_PRESENT through Flags (+0x6c), with a nonzero multipass offset.
            let mut args = [0u64; 14];
            args[0] = dma.as_mut_ptr() as u64;
            args[1] = size;
            args[6] = 4 << 32;
            args[13] = flags << 32;
            let before = args;
            let status = unsafe { dxgk_ddi_present(null_mut(), args.as_mut_ptr().cast()) };
            assert_eq!(status, invalid_handle, "flags={flags:#x}, size={size}");
            assert_eq!(args, before);
            assert_eq!(dma, [0xfeed_face; 128]);
        }
    }
    assert_eq!(
        unsafe { dxgk_ddi_present(null_mut(), null_mut()) },
        invalid_handle
    );
    // A contextless flip still reaches the existing buffer-size check.
    let mut flip = [0u64; 14];
    flip[13] = 4 << 32;
    assert_eq!(
        unsafe { dxgk_ddi_present(null_mut(), flip.as_mut_ptr().cast()) },
        0xc01e_0001u32 as i32
    );
}

// Keep the large per-adapter tables out of the ordinary test stack. The
// fixture has no physical device, hardware executor or GSP connection.
fn with_adapter(f: impl FnOnce(&mut WddmAdapterContext) + Send) {
    std::thread::scope(|scope| {
        std::thread::Builder::new()
            .stack_size(32 * 1024 * 1024)
            .spawn_scoped(scope, move || {
                let mut storage = Box::<WddmAdapterContext>::new_zeroed();
                let p = storage.as_mut_ptr();
                // SAFETY: initialize the typed objects before making a reference.
                // The remaining fields contain only raw pointers, atomic integers,
                // zero-valid queue storage, and integer arrays (as in AddDevice).
                let mut ctx = unsafe {
                    (&raw mut (*p).dxgk_interface).write(DxgkInterface::empty());
                    (&raw mut (*p).state_lock).write(SpinLock::uninit());
                    (&raw mut (*p).bar0_map).write(MappedBar0::unmapped());
                    (&raw mut (*p).adapter).write(GpuAdapter::new_added());
                    (&raw mut (*p).rm_server).write(RmServer::new());
                    (&raw mut (*p).device_group).write(rm_pool::DeviceGroup::default());
                    (&raw mut (*p).wddm_state).write(WddmState::new());
                    (&raw mut (*p).display).write(DisplayEngine::new());
                    storage.assume_init()
                };
                unsafe {
                    ctx.dispatch_mutex.init();
                    ctx.paging_mutex.init();
                    ctx.paging_events.init()
                };
                // Most contracts exercise callbacks after negotiation. Tests of
                // early queries explicitly start from an unselected model.
                ctx.model = driver_settings::DeviceModel::existing(0x2600, 0x2600);
                f(&mut ctx);
            })
            .unwrap()
            .join()
            .unwrap();
    });
}

#[test]
fn root_size_and_entry_count_are_both_outputs() {
    // 621.01 1419A03BF-3DB. Independent page-count expression and
    // boundary vectors for the narrow byte conversion and wide round-up.
    with_adapter(|ctx| {
        let inputs = (0u32..=4096).chain([
            0x1fff_fe00,
            0x1fff_fe01,
            0x1fff_ffff,
            0x2000_0000,
            0x2000_0001,
            u32::MAX,
        ]);
        for count in inputs {
            let pages = (count & 0x1fff_ffff).div_ceil(512);
            let mut a = DxgkArgGetRootPageTableSize {
                number_of_pte: count,
                physical_adapter_index: 0x55aa,
            };
            let size = unsafe { dxgk_ddi_get_root_page_table_size(from_mut(ctx).cast(), &mut a) };
            assert_eq!(
                (size, a.number_of_pte, a.physical_adapter_index),
                (pages as usize * 4096, pages * 512, 0x55aa),
                "input {count:#x}"
            );
        }
    });
}

#[test]
fn unavailable_root_query_preserves_input() {
    let mut a = DxgkArgGetRootPageTableSize {
        number_of_pte: 513,
        physical_adapter_index: 3,
    };
    let size = unsafe { dxgk_ddi_get_root_page_table_size(null_mut(), &mut a) };
    assert_eq!(
        (size, a.number_of_pte, a.physical_adapter_index),
        (0, 513, 3)
    );
    // Defensive policy outside the WDK contract. Stock dereferences args
    // even in its diagnostics, so no null-argument parity claim.
    assert_eq!(
        unsafe { dxgk_ddi_get_root_page_table_size(null_mut(), null_mut()) },
        0
    );
}

#[test]
fn vsync_boolean_all_sources() {
    with_adapter(|ctx| {
        ctx.display.init_zeroed();
        ctx.display.commit_mode(0, DisplayMode::UHD_4K_60);
        ctx.display.commit_mode(1, DisplayMode::UHD_4K_60);
        for enable in [true, false, false, true] {
            let status =
                unsafe { dxgk_ddi_control_interrupt(from_mut(ctx).cast(), 3, u8::from(enable)) };
            assert_eq!(status, 0);
            assert_eq!(ctx.wddm_state.interrupt_mask & 8 != 0, enable);
            assert_eq!(ctx.display.heads[0].vsync_enabled(), enable);
            assert_eq!(ctx.display.heads[1].vsync_enabled(), enable);
        }
    });
}

#[test]
fn vsync_v2_broadcasts_the_inverted_state_enum() {
    with_adapter(|ctx| {
        ctx.display.init_zeroed();
        ctx.display.commit_mode(0, DisplayMode::UHD_4K_60);
        ctx.display.commit_mode(1, DisplayMode::UHD_4K_60);
        for state in [0, 1, 0, 0, 1, 2] {
            let args = DxgkArgControlInterrupt2 {
                interrupt_type: 3,
                interrupt_state: state,
            };
            let status = unsafe { dxgk_ddi_control_interrupt2(from_mut(ctx).cast(), args) };
            assert_eq!(status, 0);
            assert_eq!(ctx.display.heads[0].vsync_enabled(), state == 0);
            assert_eq!(ctx.display.heads[1].vsync_enabled(), state == 0);
            assert_eq!(ctx.wddm_state.interrupt_mask & 8 != 0, state == 0);
        }
    });
}

#[test]
fn vsync_v3_checks_mappings_and_preserves_other_sources() {
    with_adapter(|ctx| {
        ctx.display.init_zeroed();
        ctx.display.commit_mode(0, DisplayMode::UHD_4K_60);
        ctx.display.commit_mode(1, DisplayMode::UHD_4K_60);
        let all = 0xffff_fffdu32;
        for (source, state, result, enabled) in [
            (1, 0, 0, 2),
            (0, 0, 0, 3),
            (1, 1, 0, 1),
            (2, 0, NtStatus::NOT_IMPLEMENTED.raw(), 1),
            (u32::MAX, 1, NtStatus::NOT_IMPLEMENTED.raw(), 1),
            (all, 1, 0, 0),
            (all, 0, 0, 3),
            (0, 2, 0, 2),
            (1, 1, 0, 0),
        ] {
            let args = DxgkArgControlInterrupt3 {
                interrupt_type: 3,
                interrupt_state: state,
                vid_pn_source_id: source,
            };
            let status = unsafe { dxgk_ddi_control_interrupt3(from_mut(ctx).cast(), &args) };
            assert_eq!(status, result);
            assert_eq!(ctx.display.heads[0].vsync_enabled(), enabled & 1 != 0);
            assert_eq!(ctx.display.heads[1].vsync_enabled(), enabled & 2 != 0);
            assert_eq!(ctx.wddm_state.interrupt_mask & 8 != 0, enabled != 0);
        }
    });
}

#[test]
fn non_vsync_does_not_alias_the_vsync_mask() {
    with_adapter(|ctx| {
        let a = DxgkArgControlInterrupt2 {
            interrupt_type: 35,
            interrupt_state: 1,
        };
        assert_eq!(
            unsafe { dxgk_ddi_control_interrupt2(from_mut(ctx).cast(), a) },
            NtStatus::NOT_IMPLEMENTED.raw()
        );
        assert_eq!(ctx.wddm_state.interrupt_mask, 0);
        assert!(!ctx.display.heads.iter().any(|h| h.vsync_enabled()));
    });
}

fn context(ctx: &mut WddmAdapterContext) -> WddmContextWrapper {
    WddmContextWrapper {
        device: 1,
        factory: nv_win_core::wddm_state::context::Factory::Ordinary,
        policy: nv_win_core::wddm_state::context::Policy {
            class: 1,
            grants: 0,
            primary_flags: 4,
            limit_ms: 2000,
        },
        adapter: from_mut(ctx),
        handle: 0xc0000001,
        node_ordinal: 0,
        physical_adapter: 0,
        owner_pid: 0,
    }
}

#[test]
fn queue_allocation_failure_clears_handle_and_releases_reservation() {
    with_adapter(|ctx| {
        let mut c = context(ctx);
        // POD, all fields are integers and raw pointers.
        let mut a: DxgkArgCreateHwQueue = unsafe { core::mem::zeroed() };
        a.h_hw_queue = from_mut(&mut c).cast();
        crate::host::fail_next_allocation();
        let status = unsafe { dxgk_ddi_create_hw_queue(from_mut(&mut c).cast(), &mut a) };
        assert_eq!(status, NtStatus::INSUFFICIENT_RESOURCES.raw());
        assert!(a.h_hw_queue.is_null());
        // The failed wrapper must not consume any queue slots.
        for _ in 0..nv_win_core::wddm_state::MAX_WDDM_HW_QUEUES {
            ctx.wddm_state.create_hw_queue(c.handle, 0x20000).unwrap();
        }
        a.h_hw_queue = from_mut(&mut c).cast();
        let status = unsafe { dxgk_ddi_create_hw_queue(from_mut(&mut c).cast(), &mut a) };
        assert_eq!(status, NtStatus::INSUFFICIENT_RESOURCES.raw());
        assert!(a.h_hw_queue.is_null());
    });
}

#[test]
fn hardware_submit_rejects_missing_inputs_before_publication() {
    with_adapter(|ctx| {
        let mut queue = WddmHwQueueWrapper {
            adapter: from_mut(ctx),
            handle: ctx.wddm_state.create_hw_queue(0xc0000001, 0x20000).unwrap(),
            fence_mode: nv_win_core::scheduler::monitored_fence::Mode::Graphics3D,
            owner: 0,
            fence_cpu_va: AtomicU64::new(0),
            fence_gpu_va: AtomicU64::new(0),
        };
        let mut private = [0u64; 0x590 / 8];
        for missing in 0..4 {
            let mut a: DxgkArgSubmitCommandToHwQueue = unsafe { core::mem::zeroed() };
            if missing != 0 {
                a.h_hw_queue = from_mut(&mut queue).cast()
            }
            if missing != 1 {
                a.dma_buffer_private_data = private.as_mut_ptr().cast()
            }
            if missing != 2 {
                a.dma_buffer_virtual_address = 0x10000
            }
            if missing != 3 {
                a.dma_buffer_size = 32
            }
            a.dma_buffer_private_data_size = 0x590;
            a.hw_queue_progress_fence_id = 0x1_0000_0001;
            let status = unsafe { dxgk_ddi_submit_command_to_hw_queue(from_mut(ctx).cast(), &a) };
            assert_eq!(
                (
                    status,
                    ctx.wddm_state.hw_queue_submissions,
                    ctx.wddm_state.last_doorbell_token
                ),
                (NtStatus::INVALID_PARAMETER.raw(), 0, 0),
                "missing {missing}"
            );
            assert!(ctx.wddm_state.take_pending_interrupt().is_none());
            assert!(private.iter().all(|&x| x == 0));
        }
    });
}

#[test]
fn monitored_fence_missing_queue_leaves_all_outputs_alone() {
    with_adapter(|ctx| {
        let mut c = context(ctx);
        for op in [0, 1, 2, 3] {
            for len in [31, 32, 40, 43, 44] {
                let mut buffer = [0xabab_ababu32; 16];
                let mut value = 9u64;
                let mut a: DxgkArgSignalMonitoredFence = unsafe { core::mem::zeroed() };
                a.kernel_submission_type = op;
                a.p_dma_buffer = buffer.as_mut_ptr().cast();
                a.dma_size = len;
                a.monitored_fence_cpu_va = from_mut(&mut value).cast();
                a.monitored_fence_gpu_va = 0x10000;
                a.monitored_fence_value = 0x1_0000_0002;
                let status =
                    unsafe { dxgk_ddi_signal_monitored_fence(from_mut(&mut c).cast(), &mut a) };
                assert_eq!(status, NtStatus::INVALID_PARAMETER.raw());
                assert_eq!(
                    (a.p_dma_buffer, a.dma_size),
                    (buffer.as_mut_ptr().cast(), len)
                );
                assert_eq!((value, buffer), (9, [0xabab_abab; 16]));
                assert!(ctx.wddm_state.take_pending_interrupt().is_none());
            }
        }
    })
}

#[test]
fn type_zero_signal_delegates_to_the_paging_manager_without_a_completion() {
    with_adapter(|ctx| {
        ctx.access.bind();
        ctx.preemption_caps.update_architecture(0x1b0, 2);
        let mut c = context(ctx);
        c.node_ordinal = 2;
        c.policy.class = 0;
        let owner = from_mut(&mut c).cast();
        let mut args: DxgkArgCreateHwQueue = unsafe { core::mem::zeroed() };
        assert_eq!(unsafe { dxgk_ddi_create_hw_queue(owner, &mut args) }, 0);
        let mut cpu = 0u64;
        let mut page = PagingBytes([0xabab_abab; 1024]);
        let mut data = [0xa5; paging::PRIVATE_SIZE];
        assert!(!ctx
            .wddm_state
            .sync_timeline
            .register_waiter(3, 0xcafe)
            .unwrap());
        let before = ctx.wddm_state.sync_timeline;
        for (stop, size, status, n) in [
            (1, 4096, 0xc01e0001u32, 0),
            (0, 43, 0xc01e0001u32, 0),
            (0, 4096, 0, 7),
        ] {
            ctx.paging_stops = paging::manager::Stops::new(stop);
            let mut a: DxgkArgSignalMonitoredFence = unsafe { core::mem::zeroed() };
            a.p_dma_buffer = page.0.as_mut_ptr().cast();
            a.dma_size = size;
            a.dma_buffer_gpu_va = 0x400000;
            a.p_dma_buffer_private_data = data.as_mut_ptr().cast();
            a.dma_buffer_private_data_size = paging::PRIVATE_SIZE as u32;
            a.multipass_offset = 0x500;
            a.monitored_fence_gpu_va = 0x1_0040_0000;
            a.monitored_fence_value = 0x2_0000_0003;
            a.monitored_fence_cpu_va = from_mut(&mut cpu).cast();
            a.h_hw_queue = args.h_hw_queue;
            crate::host::trace_begin();
            let result = unsafe { dxgk_ddi_signal_monitored_fence(owner, &mut a) };
            let events = crate::host::trace_end();
            assert_eq!(result as u32, status);
            let expected: &[u32] = if stop == 0 { &[1, 8, 2] } else { &[1, 2] };
            assert_eq!(
                events
                    .iter()
                    .map(|e| u32::from(e.0))
                    .collect::<std::vec::Vec<_>>(),
                expected
            );
            assert_eq!(events[0].1, events.last().unwrap().1);
            if stop != 0 {
                assert!(data.iter().all(|&b| b == 0xa5));
            }
            assert!(events.iter().all(|e| e.2 == 0));
            assert_eq!(a.p_dma_buffer, page.0[n..].as_mut_ptr().cast());
            assert_eq!((a.dma_size, a.multipass_offset), (size, 0x500));
            assert_eq!(a.p_dma_buffer_private_data, data.as_mut_ptr().cast());
            assert_eq!(a.dma_buffer_private_data_size, paging::PRIVATE_SIZE as u32);
            assert!(page.0[n..].iter().all(|&v| v == 0xabab_abab));
            assert_eq!(cpu, 0);
            assert_eq!(ctx.wddm_state.sync_timeline, before);
            assert!(ctx.wddm_state.take_pending_interrupt().is_none());
        }
        assert_eq!(
            (ctx.paging_counts.calls, ctx.paging_counts.with_space),
            (2, 2)
        );
        assert_eq!(
            &page.0[..7],
            &[0x20048090, 1, 0x00400000, 3, 2, 0x200180c0, 0x0800004c]
        );
        assert_eq!(unsafe { dxgk_ddi_destroy_hw_queue(args.h_hw_queue) }, 0);
    });
}

#[test]
fn aligned_signal_initializes_the_bounded_header_before_checking_space() {
    with_adapter(|ctx| {
        let mut c = context(ctx);
        let owner = from_mut(&mut c).cast();
        let mut args: DxgkArgCreateHwQueue = unsafe { core::mem::zeroed() };
        assert_eq!(unsafe { dxgk_ddi_create_hw_queue(owner, &mut args) }, 0);
        let mut page = PagingBytes([0xabab_abab; 1024]);
        let mut cpu = 7u64;
        ctx.preemption_caps.wide_signal = true;
        for (kind, room, rc, used) in [(1, 43, 0xc01e0001u32, 0u32), (2, 44, 0, 36)] {
            let mut data = [0xa5u8; 0x5a0];
            let mut a: DxgkArgSignalMonitoredFence = unsafe { core::mem::zeroed() };
            a.p_dma_buffer = page.0.as_mut_ptr().cast();
            let start = a.p_dma_buffer;
            a.kernel_submission_type = kind;
            a.dma_size = room;
            a.p_dma_buffer_private_data = data.as_mut_ptr().cast();
            a.dma_buffer_private_data_size = data.len() as u32;
            a.dma_buffer_gpu_va = 0x1_4000_0000;
            a.monitored_fence_gpu_va = 0x50000;
            a.monitored_fence_value = 8;
            a.monitored_fence_cpu_va = from_mut(&mut cpu).cast();
            a.h_hw_queue = args.h_hw_queue;
            assert_eq!(
                unsafe { dxgk_ddi_signal_monitored_fence(owner, &mut a) } as u32,
                rc
            );
            assert_eq!(private_word(&data, 0), 5);
            let mut expected = [0u8; 0x590];
            expected[..4].copy_from_slice(&5u32.to_le_bytes());
            expected[4..8].copy_from_slice(&used.to_le_bytes());
            for (at, value) in [
                (8, start as u64),
                (0x38, a.dma_buffer_gpu_va),
                (0x100, data.as_ptr() as u64 + 0x590),
                (0x140, c.adapter as u64),
                (0x148, c.device as u64),
            ] {
                expected[at..at + 8].copy_from_slice(&value.to_le_bytes());
            }
            assert_eq!(&data[..0x590], &expected);
            assert_eq!(&data[0x590..], &[0xa5; 16]);
            assert_eq!(a.p_dma_buffer as usize, start as usize + used as usize);
            assert_eq!(a.dma_size, room - used);
            assert_eq!(cpu, 7);
            assert!(page.0[used as usize / 4..]
                .iter()
                .all(|&v| v == 0xabab_abab));
            assert!(ctx.wddm_state.take_pending_interrupt().is_none());
        }
        assert_eq!(unsafe { dxgk_ddi_destroy_hw_queue(args.h_hw_queue) }, 0);
    });
}

#[test]
fn building_a_monitored_fence_does_not_complete_or_consume_waiters() {
    with_adapter(|ctx| {
        let mut c = context(ctx);
        let mut args: DxgkArgCreateHwQueue = unsafe { core::mem::zeroed() };
        let owner = from_mut(&mut c).cast();
        assert_eq!(
            unsafe { dxgk_ddi_create_hw_queue(owner, &mut args) },
            NtStatus::SUCCESS.raw()
        );
        ctx.preemption_caps.wide_signal = true;
        assert!(!ctx
            .wddm_state
            .sync_timeline
            .register_waiter(2, 0xbeef)
            .unwrap());
        let initial = ctx.wddm_state.sync_timeline;
        let mut cpu = 1u64;
        // Synthetic 735c candidate. Preserve a 228-byte Blt prefix.
        for kind in [2, 1] {
            let mut page = PagingBytes([0xabab_abab; 1024]);
            let mut data = [0; 0x590 / 4];
            data[0] = 2u32;
            data[1] = 228;
            let mut a: DxgkArgSignalMonitoredFence = unsafe { core::mem::zeroed() };
            a.kernel_submission_type = kind;
            a.p_dma_buffer = page.0[57..].as_mut_ptr().cast();
            a.dma_size = 4096 - 228;
            a.p_dma_buffer_private_data = data.as_mut_ptr().cast();
            a.dma_buffer_private_data_size = 0x590;
            a.monitored_fence_gpu_va = 0x4087_632000;
            a.monitored_fence_value = 2;
            a.monitored_fence_cpu_va = from_mut(&mut cpu).cast();
            a.h_hw_queue = args.h_hw_queue;
            assert_eq!(
                unsafe { dxgk_ddi_signal_monitored_fence(owner, &mut a) },
                NtStatus::SUCCESS.raw()
            );
            assert_eq!(data[0], 2);
            assert_eq!(data[1], 264);
            assert!(data[2..].iter().all(|&v| v == 0));
            assert_eq!(a.dma_size, 4096 - 264);
            assert_eq!(a.p_dma_buffer, page.0[66..].as_mut_ptr().cast());
            assert_eq!(
                &page.0[57..66],
                &[
                    0x20040056, 2, 0, 0x87632000, 0x40, 0x2001005a, 0x0800403c, 0x2001005a,
                    0x1000003f
                ]
            );
            assert_eq!(page.0[56], 0xabab_abab);
            assert_eq!(page.0[66], 0xabab_abab);
            assert_eq!(cpu, 1);
            assert_eq!(ctx.wddm_state.sync_timeline, initial);
            assert!(ctx.wddm_state.take_pending_interrupt().is_none());
        }
        assert_eq!(
            unsafe { dxgk_ddi_destroy_hw_queue(args.h_hw_queue) },
            NtStatus::SUCCESS.raw()
        );
    })
}

#[test]
fn monitored_fence_rejects_invalid_type_short_dma_and_never_writes_cpu_va() {
    with_adapter(|ctx| {
        let mut c = context(ctx);
        let mut q_args: DxgkArgCreateHwQueue = unsafe { core::mem::zeroed() };
        assert_eq!(
            unsafe { dxgk_ddi_create_hw_queue(from_mut(&mut c).cast(), &mut q_args) },
            NtStatus::SUCCESS.raw()
        );
        let h_queue = q_args.h_hw_queue;
        assert!(!h_queue.is_null());

        // The cache accepts only this queue's live context identity.
        let mut unrelated = context(ctx);
        unrelated.handle = 0xc0000002;
        let mut wrong: DxgkArgSignalMonitoredFence = unsafe { core::mem::zeroed() };
        wrong.h_hw_queue = h_queue;
        wrong.monitored_fence_gpu_va = 0x10000;
        let queue = unsafe { &*h_queue.cast::<WddmHwQueueWrapper>() };
        assert_eq!(
            unsafe { dxgk_ddi_signal_monitored_fence(from_mut(&mut unrelated).cast(), &mut wrong) },
            NtStatus::INVALID_PARAMETER.raw()
        );
        assert_eq!(queue.fence_gpu_va.load(Ordering::Relaxed), 0);

        // Unsupported submission type 3 must fail with INVALID_PARAMETER and not touch CPU VA.
        let mut cpu_val = 7u64;
        let mut buf = [0xcccc_ccccu32; 16];
        let mut a: DxgkArgSignalMonitoredFence = unsafe { core::mem::zeroed() };
        a.kernel_submission_type = 3;
        a.p_dma_buffer = buf.as_mut_ptr().cast();
        a.dma_size = 64;
        a.monitored_fence_gpu_va = 0x0001_0000_0002_0000;
        a.monitored_fence_value = 0x1122_3344_5566_7788;
        a.monitored_fence_cpu_va = from_mut(&mut cpu_val).cast();
        a.h_hw_queue = h_queue;
        assert_eq!(
            unsafe { dxgk_ddi_signal_monitored_fence(from_mut(&mut c).cast(), &mut a) },
            NtStatus::INVALID_PARAMETER.raw()
        );
        assert_eq!(cpu_val, 7);
        assert_eq!(buf, [0xcccc_cccc; 16]);
        assert_eq!(
            queue.fence_cpu_va.load(Ordering::Relaxed),
            a.monitored_fence_cpu_va as u64
        );
        assert_eq!(
            queue.fence_gpu_va.load(Ordering::Relaxed),
            a.monitored_fence_gpu_va
        );

        // Capacity < 44 B (floor(dma_size / 4) <= 10) must return STATUS_GRAPHICS_INSUFFICIENT_DMA_BUFFER.
        for short_len in [31u32, 32, 40, 43] {
            let mut a: DxgkArgSignalMonitoredFence = unsafe { core::mem::zeroed() };
            a.kernel_submission_type = 1;
            a.p_dma_buffer = buf.as_mut_ptr().cast();
            a.dma_size = short_len;
            a.monitored_fence_gpu_va = 0x0001_0000_0002_0000;
            a.monitored_fence_value = 42;
            a.monitored_fence_cpu_va = from_mut(&mut cpu_val).cast();
            a.h_hw_queue = h_queue;
            assert_eq!(
                unsafe { dxgk_ddi_signal_monitored_fence(from_mut(&mut c).cast(), &mut a) },
                0xC01E_0001u32 as i32
            );
            assert_eq!(a.p_dma_buffer, buf.as_mut_ptr().cast());
            assert_eq!(a.dma_size, short_len);
            assert_eq!(cpu_val, 7);
        }

        // Null DMA buffer with non-null CPU VA must NEVER write CPU VA from the CPU.
        let mut a: DxgkArgSignalMonitoredFence = unsafe { core::mem::zeroed() };
        a.kernel_submission_type = 1;
        a.dma_size = 64;
        a.monitored_fence_gpu_va = 0x10000;
        a.monitored_fence_value = 99;
        a.monitored_fence_cpu_va = from_mut(&mut cpu_val).cast();
        a.h_hw_queue = h_queue;
        let _ = unsafe { dxgk_ddi_signal_monitored_fence(from_mut(&mut c).cast(), &mut a) };
        assert_eq!(cpu_val, 7);

        // Valid 44 B submission on Graphics node (mode 1) with wide_signal=true emits 9 DW (36 B)
        // and updates p_dma_buffer, dma_size, and private_data+4.
        ctx.preemption_caps.wide_signal = true;
        let mut priv_data = [0u32; 4];
        priv_data[1] = 16;
        let mut a: DxgkArgSignalMonitoredFence = unsafe { core::mem::zeroed() };
        a.kernel_submission_type = 1;
        a.p_dma_buffer = buf.as_mut_ptr().cast();
        a.dma_size = 44;
        a.p_dma_buffer_private_data = priv_data.as_mut_ptr().cast();
        a.dma_buffer_private_data_size = 16;
        a.monitored_fence_gpu_va = 0x0000_00ab_cdef_1234;
        a.monitored_fence_value = 0x1122_3344_5566_7788;
        a.monitored_fence_cpu_va = from_mut(&mut cpu_val).cast();
        a.h_hw_queue = h_queue;
        assert_eq!(
            unsafe { dxgk_ddi_signal_monitored_fence(from_mut(&mut c).cast(), &mut a) },
            NtStatus::SUCCESS.raw()
        );
        let consumed = (a.p_dma_buffer as usize) - (buf.as_ptr() as usize);
        let expected_consumed = if ((buf.as_ptr() as usize + 36) & 0xfff) == 0 {
            44
        } else {
            36
        };
        assert_eq!(consumed, expected_consumed);
        assert_eq!(a.dma_size, 44 - expected_consumed as u32);
        assert_eq!(priv_data[1], 16 + expected_consumed as u32);
        assert_eq!(cpu_val, 7);
        assert_eq!(
            buf[..9],
            [
                0x2004_0056,
                0x5566_7788,
                0x1122_3344,
                0xcdef_1234,
                0x0000_00ab,
                0x2001_005a,
                0x0800_403c,
                0x2001_005a,
                0x1000_003f,
            ]
        );

        assert_eq!(
            unsafe { dxgk_ddi_destroy_hw_queue(h_queue) },
            NtStatus::SUCCESS.raw()
        );
    })
}

#[test]
fn submissions_use_their_own_pre_dispatch_status() {
    // C01, C02, C05 have three different outer error policies.
    let result = unsafe {
        [
            dxgk_ddi_submit_command(null_mut(), core::ptr::null()),
            dxgk_ddi_submit_command_virtual(null_mut(), core::ptr::null()),
            dxgk_ddi_submit_command_to_hw_queue(null_mut(), core::ptr::null()),
        ]
    };
    assert_eq!(
        result,
        [
            0,
            NtStatus::NOT_SUPPORTED.raw(),
            NtStatus::INVALID_PARAMETER.raw()
        ]
    );
}

#[test]
fn virtual_submission_without_private_pointer_does_not_reserve_a_lane() {
    with_adapter(|ctx| {
        let mut c = context(ctx);
        let mut a: DxgkArgSubmitCommandVirtual = unsafe { core::mem::zeroed() };
        a.h_context = from_mut(&mut c).cast();
        let seq = ctx.gp_sequences;
        let status = unsafe { dxgk_ddi_submit_command_virtual(from_mut(ctx).cast(), &a) };
        assert_eq!(status, NtStatus::NOT_SUPPORTED.raw());
        assert_eq!(ctx.gp_sequences, seq);
        assert_eq!(ctx.wddm_state.virtual_commands_submitted, 0);
        assert_eq!(ctx.d3d_q_tail.load(Ordering::Acquire), 0);
    });
}

#[test]
fn no_adapter_leaves_engine_query_and_reset_outputs_untouched() {
    let mut group = QueryDependentEngineGroup {
        node_ordinal: 0,
        engine_ordinal: 0,
        dependent_node_ordinal_mask: 0xaaaa_0000_5555_1111,
    };
    let mut status = [0, 0, 0xeeee_eeeeu32];
    let mut reset = [0, 0, 0xcccc_ccccu32];
    let results = unsafe {
        [
            dxgk_ddi_query_dependent_engine_group(null_mut(), from_mut(&mut group).cast()),
            dxgk_ddi_query_engine_status(null_mut(), status.as_mut_ptr().cast()),
            dxgk_ddi_reset_engine(null_mut(), reset.as_mut_ptr().cast()),
            dxgk_ddi_reset_hw_engine(null_mut(), reset.as_mut_ptr().cast()),
        ]
    };
    assert_eq!(
        (results, group.dependent_node_ordinal_mask, status, reset),
        (
            [
                0,
                0,
                NtStatus::INVALID_PARAMETER.raw(),
                NtStatus::INVALID_PARAMETER.raw()
            ],
            0xaaaa_0000_5555_1111,
            [0, 0, 0xeeee_eeee],
            [0, 0, 0xcccc_cccc]
        )
    );
}

#[test]
fn preemption_and_timeout_no_adapter_skip_dispatch() {
    let result = unsafe {
        [
            dxgk_ddi_preempt_command(null_mut(), core::ptr::null()),
            dxgk_ddi_reset_from_timeout(null_mut()),
            dxgk_ddi_restart_from_timeout(null_mut()),
        ]
    };
    assert_eq!(result, [0; 3]);
}

#[test]
fn missing_allocation_private_data_cannot_publish_an_opening() {
    with_adapter(|ctx| {
        ctx.access.bind();
        let mut device = WddmDeviceWrapper {
            opens: allocation::Device::new(0),
            adapter: from_mut(ctx),
            handle: ctx.wddm_state.create_device(0).unwrap(),
        };
        let mut item: DxgkOpenAllocationInfo = unsafe { core::mem::zeroed() };
        item.h_allocation = 1;
        let mut a: DxgkArgOpenAllocation = unsafe { core::mem::zeroed() };
        a.p_open_allocation = &mut item;
        a.num_allocations = 1;
        let status = unsafe {
            dxgk_ddi_open_allocation(from_mut(&mut device).cast(), from_mut(&mut a).cast())
        };
        assert_eq!(status, NtStatus::INVALID_PARAMETER.raw());
        assert!(item.h_device_specific_allocation.is_null());
        assert_eq!(
            unsafe { dxgk_ddi_close_allocation(null_mut(), null_mut()) },
            0
        );
    });
}

#[test]
fn open_allocation_rejects_a_bad_second_item_and_out_of_range_subresource() {
    with_adapter(|ctx| {
        ctx.access.bind();
        let mut device = WddmDeviceWrapper {
            opens: allocation::Device::new(0),
            adapter: from_mut(ctx),
            handle: ctx.wddm_state.create_device(0).unwrap(),
        };
        let mut private = [[0x5au8; 0x24b]; 2];
        let mut items: [DxgkOpenAllocationInfo; 2] = unsafe { core::mem::zeroed() };
        for (i, item) in items.iter_mut().enumerate() {
            item.h_allocation = i as u32 + 1;
            item.p_private_driver_data = private[i].as_mut_ptr().cast();
            item.private_driver_data_size = 0x24a;
        }
        let mut a: DxgkArgOpenAllocation = unsafe { core::mem::zeroed() };
        a.num_allocations = 2;
        a.p_open_allocation = items.as_mut_ptr();
        a.subresource_offset = 1234;
        a.pitch = 42;
        for (subresource, size) in [(0, 0x249), (0, 0x24b), (2, 0x24a), (u32::MAX, 0x24a)] {
            a.subresource_index = subresource;
            items[1].private_driver_data_size = size;
            let status = unsafe {
                dxgk_ddi_open_allocation(from_mut(&mut device).cast(), from_mut(&mut a).cast())
            };
            assert_eq!(status, NtStatus::INVALID_PARAMETER.raw());
            assert!(items
                .iter()
                .all(|i| i.h_device_specific_allocation.is_null()));
            assert_eq!(private, [[0x5au8; 0x24b]; 2]);
            assert_eq!((a.subresource_offset, a.pitch), (1234, 42));
        }
    });
}

// 621.01 141955a00 / 1419b5bd0 and indexed KMT control on the same
// single-member GB202 guest. Output4 has a pointer and a caller stride.
fn segment_query(ctx: &mut WddmAdapterContext, kind: u32, out: &mut [u8]) -> i32 {
    let mut input = 0u64;
    let mut q: DxgkArgQueryAdapterInfo = unsafe { core::mem::zeroed() };
    q.r#type = kind;
    q.input_data = from_mut(&mut input).cast();
    q.input_data_size = if kind == 11 { 4 } else { 8 };
    q.output_data = out.as_mut_ptr().cast();
    q.output_data_size = out.len() as u32;
    unsafe { dxgk_ddi_query_adapter_info(from_mut(ctx).cast(), &mut q) }
}

#[test]
fn disabled_pbmm_does_not_write_the_modern_queries() {
    with_adapter(|ctx| {
        for kind in [42, 43, 45] {
            let mut count = [0x77; 8];
            assert_eq!(
                segment_query(ctx, kind, &mut count),
                NtStatus::INVALID_PARAMETER.raw()
            );
            assert_eq!(count, [0x77; 8]);
        }
        let mut absent = [0u8; 0x28];
        assert_eq!(
            segment_query(ctx, 4, &mut absent),
            NtStatus::INVALID_PARAMETER.raw()
        );
        assert_eq!(absent, [0; 0x28]);
    });
}

#[test]
fn segment_query_preserves_zero_stride_on_the_count_pass() {
    with_adapter(|ctx| {
        let mut h = [0; 0x28];
        assert_eq!(segment_query(ctx, 11, &mut h), 0);
        assert_eq!(&h[..4], &2u32.to_le_bytes());
        assert_eq!(&h[0x20..], &[0; 8]);
        assert_eq!(&h[0x10..0x14], &1u32.to_le_bytes());
    });
}

#[test]
fn segment_provider_exports_the_coherent_aperture_before_bar1() {
    with_adapter(|ctx| {
        ctx.adapter.bar1.physical_address = 0x3828_0000_0000;
        ctx.adapter.bar1.size = 32u64 << 30;
        for stride in [0x58usize, 0x60, 0x68] {
            let mut h = [0; 0x28];
            let mut desc = [0u8; 0xd8];
            desc[stride * 2..].fill(0xa5);
            h[..4].copy_from_slice(&2u32.to_le_bytes());
            h[8..16].copy_from_slice(&(desc.as_mut_ptr() as usize).to_le_bytes());
            h[0x20..].copy_from_slice(&stride.to_le_bytes());
            assert_eq!(segment_query(ctx, 11, &mut h), 0);
            let flags = |off| u32::from_le_bytes(desc[off..off + 4].try_into().unwrap());
            assert_eq!(flags(0) & 0x180095, 0x100091);
            assert_eq!(flags(stride) & 0x180095, 0x080000);
            assert_eq!(&h[0x10..0x14], &1u32.to_le_bytes());
            assert_eq!(&desc[0x28..0x30], &[0; 8]);
            assert_eq!(&desc[stride + 0x28..stride + 0x30], &[0; 8]);
            assert!(desc[stride * 2..].iter().all(|&v| v == 0xa5));
        }
    });
}

#[test]
fn descriptor_writes_preserve_caller_flags_and_unused_fields() {
    let mut desc = [0x55; 0x68];
    fill_segment_descriptor4(0, None, 0, Some(0x4_0000_0000), &mut desc).unwrap();
    assert_eq!(&desc[4..8], &[0x55; 4]);
    assert_eq!(desc[3], 0x55);
    assert_eq!(&desc[0x30..0x38], &[0x55; 8]);
    assert_eq!(&desc[0x38..0x3c], &[0; 4]);
    assert_eq!(&desc[0x40..0x58], &[0x55; 0x18]);
    assert_eq!(&desc[0x60..], &[0x55; 8]);
}

#[test]
fn paging_table_levels_use_the_provider_roles_and_keep_implicit_system_memory() {
    with_adapter(|ctx| {
        ctx.access.bind();
        for (id, leaf, parent) in [(0, 0x60f, 0x1e), (1, 0x60f, 0x1e), (2, 0x601, 0x12)] {
            let entries = [DxgkPte {
                flags: 1 | (id << 5),
                page_address: 0x820,
            }; 3];
            for level in [0, 1, 2, 3] {
                let mut out = [0xaaaa_aaaa_aaaa_aaaau64; 8];
                let mut arg: DxgkArgBuildPagingBuffer = unsafe { core::mem::zeroed() };
                arg.operation = 11;
                let mut system = context(ctx);
                system.node_ordinal = nv_win_core::wddm_state::PAGING_NODE;
                arg.h_system_context = from_mut(&mut system).cast();
                let u = unsafe {
                    &mut *arg
                        .payload
                        .as_mut_ptr()
                        .cast::<DxgkBuildPagingUpdatePageTable>()
                };
                u.page_table_level = level;
                u.page_table_address_lo = out.as_mut_ptr() as u64;
                u.p_page_table_entries = entries.as_ptr();
                u.num_page_table_entries = 3;
                assert_eq!(
                    unsafe {
                        dxgk_ddi_build_paging_buffer(
                            from_mut(ctx).cast(),
                            from_mut(&mut arg).cast(),
                        )
                    },
                    0
                );
                let bits = if level == 0 { leaf } else { parent };
                assert_eq!(arg.multipass_offset, 3);
                for i in 0..3 {
                    let index = if level == 1 { 2 * i + 1 } else { i };
                    assert_eq!(out[index], 0x820000 | bits, "level {level} segment {id}");
                    if level == 1 {
                        assert_eq!(out[index - 1], 0x10);
                    }
                }
            }
        }
    });
}

#[test]
fn paging_progress_is_a_logical_entry_count_and_complete_reentry_touches_nothing() {
    with_adapter(|ctx| {
        ctx.access.bind();
        let primary = [DxgkPte {
            flags: 3,
            page_address: 0,
        }];
        let secondary = [DxgkPte {
            flags: 0x41,
            page_address: 0x124,
        }];
        let mut words = [0x55u64; 12];
        let mut arg: DxgkArgBuildPagingBuffer = unsafe { core::mem::zeroed() };
        arg.operation = 11;
        let mut system = context(ctx);
        system.node_ordinal = nv_win_core::wddm_state::PAGING_NODE;
        arg.h_system_context = from_mut(&mut system).cast();
        arg.multipass_offset = 1;
        let u = unsafe {
            &mut *arg
                .payload
                .as_mut_ptr()
                .cast::<DxgkBuildPagingUpdatePageTable>()
        };
        u.page_table_level = 1;
        u.flags = 1;
        u.start_index = 2;
        u.num_page_table_entries = 3;
        u.p_page_table_entries = primary.as_ptr();
        u.p_page_table_entries_64kb = secondary.as_ptr();
        u.page_table_address_lo = words.as_mut_ptr() as u64;
        assert_eq!(
            unsafe {
                dxgk_ddi_build_paging_buffer(from_mut(ctx).cast(), from_mut(&mut arg).cast())
            },
            0
        );
        assert_eq!(arg.multipass_offset, 3);
        assert_eq!(
            words,
            [0x55, 0x55, 0x55, 0x55, 0x55, 0x55, 8, 0, 8, 0, 0x55, 0x55]
        );
        words.fill(0x44);
        assert_eq!(
            unsafe {
                dxgk_ddi_build_paging_buffer(from_mut(ctx).cast(), from_mut(&mut arg).cast())
            },
            0
        );
        assert_eq!(words, [0x44; 12]);
    });
}

#[test]
fn paging_declines_gpu_virtual_and_unknown_physical_segment_before_progress() {
    with_adapter(|ctx| {
        ctx.access.bind();
        let mut arg: DxgkArgBuildPagingBuffer = unsafe { core::mem::zeroed() };
        arg.operation = 11;
        let mut system = context(ctx);
        system.node_ordinal = nv_win_core::wddm_state::PAGING_NODE;
        arg.h_system_context = from_mut(&mut system).cast();
        for mode in [1, 2] {
            let u = unsafe {
                &mut *arg
                    .payload
                    .as_mut_ptr()
                    .cast::<DxgkBuildPagingUpdatePageTable>()
            };
            u.update_mode = mode;
            u.num_page_table_entries = 2;
            assert_eq!(
                unsafe {
                    dxgk_ddi_build_paging_buffer(from_mut(ctx).cast(), from_mut(&mut arg).cast())
                },
                NtStatus::NOT_SUPPORTED.raw()
            );
            assert_eq!(arg.multipass_offset, 0);
        }
    });
}

#[test]
fn paging_missing_large_allocation_rejects_before_updating_either_bank() {
    with_adapter(|ctx| {
        ctx.access.bind();
        let mut arg: DxgkArgBuildPagingBuffer = unsafe { core::mem::zeroed() };
        arg.operation = 11;
        let mut system = context(ctx);
        system.node_ordinal = nv_win_core::wddm_state::PAGING_NODE;
        arg.h_system_context = from_mut(&mut system).cast();
        let primary = [
            DxgkPte {
                flags: 0x41,
                page_address: 0x100,
            },
            DxgkPte {
                flags: 0x441,
                page_address: 0x400,
            },
        ];
        let mut words = [0x44u64; 4];
        let u = unsafe {
            &mut *arg
                .payload
                .as_mut_ptr()
                .cast::<DxgkBuildPagingUpdatePageTable>()
        };
        u.page_table_level = 1;
        u.p_page_table_entries = primary.as_ptr();
        u.page_table_address_lo = words.as_mut_ptr() as u64;
        u.num_page_table_entries = 2;
        assert_eq!(
            unsafe {
                dxgk_ddi_build_paging_buffer(from_mut(ctx).cast(), from_mut(&mut arg).cast())
            },
            NtStatus::NOT_SUPPORTED.raw()
        );
        assert_eq!(arg.multipass_offset, 0);
        assert_eq!(words, [0x44; 4]);
    });
}

fn private_allocation(selectors: [u8; 3]) -> [u8; 0x24a] {
    let mut private = [0u8; 0x24a];
    private[..4].copy_from_slice(&nv_win_abi::wddm::NVL_ESC_SIGNATURE.to_le_bytes());
    private[4..8].copy_from_slice(&0x0001_0004u32.to_le_bytes());
    private[8..12].copy_from_slice(&0x24au32.to_le_bytes());
    private[12..16].copy_from_slice(&0x4e56_4458u32.to_le_bytes());
    private[0x72] = selectors[0];
    private[0x76] = selectors[1];
    private[0x7a] = selectors[2];
    private[0x112..0x116].copy_from_slice(&4096u32.to_le_bytes());
    private
}

// Private payload at +10. Selectors at +72/+76/+7a are inputs from
// the UMD. The write mask is restricted to the read mask at 1418d12d3.
fn check_placement(selectors: [u8; 3], explicit: u8, kind: u32, expected: [u32; 4]) {
    with_adapter(move |ctx| {
        let mut private = private_allocation(selectors);
        private[0x7e] = explicit;
        if kind == 5 {
            private[0x17] |= 1;
        }
        private[0x1e6..0x1ea].copy_from_slice(&kind.to_le_bytes());
        let mut info: DxgkAllocationInfo = unsafe { core::mem::zeroed() };
        info.p_private_driver_data = private.as_mut_ptr().cast();
        info.private_driver_data_size = private.len() as u32;
        let id =
            unsafe { create_allocation_record(ctx, &mut info) }.expect("valid ordinary placement");
        let stored = unsafe { (*info.h_allocation.cast::<allocation::Backing>()).entry };
        assert_eq!(stored.handle, id);
        let output = [
            info.supported_read_segment_set,
            info.supported_write_segment_set,
            info.preferred_segment,
            info.eviction_segment_set,
        ];
        unsafe { release_allocation_record(ctx, info.h_allocation) };
        assert_eq!(output, expected, "selectors {selectors:?}");
        assert_eq!(stored.segment_id, expected[2] & 31);
    });
}

#[test]
fn independent_read_write_and_public_eviction_masks() {
    check_placement([3, 1, 1], 0, 0, [3, 2, 2, 1]);
    check_placement([3, 2, 2], 0, 0, [3, 1, 1, 1]);
    check_placement([1, 3, 1], 0, 0, [2, 2, 2, 1]);
}

#[test]
fn private_masks_encode_both_preference_orders_and_the_fifth_slot() {
    check_placement([3, 3, 1], 0, 0, [3, 3, 0x0100_1002, 1]);
    check_placement([3, 3, 2], 0, 0, [3, 3, 0x0200_2001, 1]);
    check_placement([0x43, 0x43, 1], 0, 0, [3, 3, 0x0104_1002, 1]);
    check_placement([0x42, 0x42, 2], 0, 0, [1, 1, 0x0100_1001, 1]);
}

#[test]
fn selectors_default_translate_and_obey_explicit_segment_override() {
    check_placement([0, 0, 2], 0, 0, [1, 1, 1, 1]);
    check_placement([8, 8, 8], 0, 0, [1, 1, 1, 1]);
    check_placement([0x20, 0x20, 0x20], 0, 0, [1, 1, 1, 1]);
    check_placement([3, 3, 1], 1, 5, [1, 1, 1, 1]);
    check_placement([3, 3, 2], 2, 5, [2, 2, 2, 1]);
    check_placement([3, 3, 1], 1, 4, [3, 3, 0x0100_1002, 1]);
}

#[test]
fn invalid_private_allocation_does_not_publish_or_rewrite_data() {
    with_adapter(|ctx| {
        for case in 0..13 {
            let mut p = private_allocation([1, 1, 1]);
            let mut info: DxgkAllocationInfo = unsafe { core::mem::zeroed() };
            info.private_driver_data_size = p.len() as u32;
            info.p_private_driver_data = p.as_mut_ptr().cast();
            info.allocation_priority = 0x1234;
            match case {
                0 => info.p_private_driver_data = null_mut(),
                1 => info.private_driver_data_size = 0xf,
                2 => p[0] ^= 1,
                3 => p[6] = 2,
                4 => p[8] -= 1,
                5 => p[12..16].fill(0),
                6 => p[0x75] = 1,
                7 => p[0x77] = 1,
                8 => p[0x7b] = 1,
                9 => p[0x7a] = 0,
                10 => p[0x7a] = 3,
                11 => {
                    p[0x22] = 1;
                    p[0x72] |= 0x80;
                }
                _ => p[0x76] = 4,
            }
            let saved = p;
            let status = unsafe { create_allocation_record(ctx, &mut info) };
            if status.is_ok() {
                unsafe { release_allocation_record(ctx, info.h_allocation) };
            }
            assert_eq!(status, Err(NtStatus::INVALID_PARAMETER), "case {case}");
            assert_eq!(info.allocation_priority, 0x1234);
            assert!(info.h_allocation.is_null());
            assert_eq!(p, saved);
        }
    });
}

#[test]
fn segment_capacity_admits_equality_and_uses_the_union() {
    with_adapter(|ctx| {
        ctx.adapter.bar1.physical_address = 0x3828_0000_0000;
        ctx.adapter.bar1.size = 32 << 20;
        for (size, selectors, ok) in [
            (32 << 20, [1, 1, 1], true),
            ((32 << 20) + 4096, [1, 1, 1], false),
            ((32 << 20) + 4096, [3, 1, 1], true),
            (4096, [0x80, 0x80, 0x80], false),
        ] {
            let mut private = private_allocation(selectors);
            private[0x112..0x116].copy_from_slice(&u32::to_le_bytes(size));
            let mut info: DxgkAllocationInfo = unsafe { core::mem::zeroed() };
            info.private_driver_data_size = private.len() as u32;
            info.p_private_driver_data = private.as_mut_ptr().cast();
            let result = unsafe { create_allocation_record(ctx, &mut info) };
            if result.is_ok() {
                unsafe { release_allocation_record(ctx, info.h_allocation) };
            }
            if ok {
                assert!(result.is_ok());
            } else {
                assert_eq!(result, Err(NtStatus::NO_MEMORY));
                assert!(info.h_allocation.is_null());
            }
        }
    });
}

fn call_standard(
    ctx: &mut WddmAdapterContext,
    kind: u32,
    index: u32,
    data: &mut [u32; 10],
    p: &mut [u8; 0x24a],
) -> i32 {
    let mut args = [
        kind as u64,
        data.as_mut_ptr() as u64,
        p.as_mut_ptr() as u64,
        p.len() as u64,
        0,
        u64::from(index) << 32,
    ];
    unsafe {
        dxgk_ddi_get_standard_allocation_driver_data(from_mut(ctx).cast(), args.as_mut_ptr().cast())
    }
}

#[test]
fn unlinked_standard_allocation_has_no_adapter_mask_or_duplicate_size() {
    with_adapter(|ctx| {
        for (kind, selector, usage) in [(1, 1, 0x804u32), (2, 0x40, 0x1200), (3, 0x40, 0x2200)] {
            let mut p = [0x77; 0x24a];
            let mut data = [33, 9, 21, 60, 1, 0, 0, 0, 0, 0];
            assert_eq!(call_standard(ctx, kind, 0, &mut data, &mut p), 0);
            assert_eq!(&p[0x92..0x94], &[0; 2]);
            assert_eq!(&p[0x116..0x11e], &[0; 8]);
            assert_eq!(&p[0x20..0x24], &usage.to_le_bytes());
            assert_eq!([p[0x72], p[0x76], p[0x7a]], [selector; 3]);
            assert_eq!(
                call_standard(ctx, kind, 1, &mut data, &mut p),
                NtStatus::INVALID_PARAMETER.raw()
            );
        }
    });
}

#[test]
fn successful_allocation_clears_the_input_fields_and_preserves_priority() {
    with_adapter(|ctx| {
        for (input, expected) in [
            (0u32, 0x7810_0000u32),
            (0x7800_0000, 0x7800_0000),
            (0xa000_0000, 0xa000_0000),
        ] {
            let mut p = private_allocation([1, 1, 1]);
            p[0x8a..0x8e].copy_from_slice(&input.to_le_bytes());
            let mut info: DxgkAllocationInfo = unsafe { core::mem::zeroed() };
            info.p_private_driver_data = p.as_mut_ptr().cast();
            info.private_driver_data_size = p.len() as u32;
            info.flags2 = u32::MAX;
            unsafe { create_allocation_record(ctx, &mut info) }.unwrap();
            unsafe { release_allocation_record(ctx, info.h_allocation) };
            assert_eq!(info.allocation_priority, expected);
            assert!(info.p_private_driver_data.is_null());
            assert_eq!(info.private_driver_data_size, 0);
            assert_eq!(info.flags2, 0);
        }
    });
}

#[test]
fn allocation_size_selects_width_and_serializes_the_final_extent() {
    with_adapter(|ctx| {
        for (wide, x, y, rows, pitch, expected) in [
            (false, 0x4000, 0, 1, 4096, Some(0x4000u64)),
            (false, 0x1000, 0, 4, 4096, Some(0x4000)),
            (true, 0, 0x3000, 1, 4096, Some(0x3000)),
            (false, 0x1000, 0x2000, 1, 4096, None),
            (true, 0x2000, 0x2000, 1, 4096, None),
        ] {
            let mut p = private_allocation([2, 2, 2]);
            p[0x10..0x18].copy_from_slice(&(u64::from(wide) << 50).to_le_bytes());
            p[0x6a..0x6e].copy_from_slice(&u32::to_le_bytes(rows));
            p[0x10e..0x112].copy_from_slice(&u32::to_le_bytes(pitch));
            p[0x112..0x116].copy_from_slice(&u32::to_le_bytes(x));
            p[0x116..0x11e].copy_from_slice(&u64::to_le_bytes(y));
            p[0xce..0xd6].copy_from_slice(&0x1000u64.to_le_bytes());
            let mut info: DxgkAllocationInfo = unsafe { core::mem::zeroed() };
            info.p_private_driver_data = p.as_mut_ptr().cast();
            info.private_driver_data_size = p.len() as u32;
            let res = unsafe { create_allocation_record(ctx, &mut info) };
            if res.is_ok() {
                unsafe { release_allocation_record(ctx, info.h_allocation) };
            }
            match expected {
                Some(n) => {
                    res.unwrap();
                    assert_eq!(info.size as u64, n);
                    assert_eq!(&p[0xca..0xce], &u32::to_le_bytes(pitch));
                    assert_eq!(&p[0xce..0xd6], &n.to_le_bytes());
                    assert_eq!(&p[0xd6..0xde], &(n - 1).to_le_bytes());
                }
                None => assert_eq!(res, Err(NtStatus::INVALID_PARAMETER)),
            }
        }
    });
}

#[test]
fn legacy_segment_exports_use_fixed_layouts_without_a_stride_field() {
    with_adapter(|ctx| {
        ctx.adapter.bar1.physical_address = 0x3828_0000_0000;
        ctx.adapter.bar1.size = 32 << 30;
        for (kind, stride, flags, base) in [(2, 0x38usize, 0x30usize, 0usize), (5, 0x48, 0, 8)] {
            let mut header = [0u8; 0x20];
            assert_eq!(segment_query(ctx, kind, &mut header), 0);
            assert_eq!(&header[..4], &2u32.to_le_bytes());
            let mut table = [0x55u8; 0x98];
            header[8..16].copy_from_slice(&(table.as_mut_ptr() as usize).to_le_bytes());
            assert_eq!(segment_query(ctx, kind, &mut header), 0);
            assert_eq!(&header[0x10..0x14], &1u32.to_le_bytes());
            assert_eq!(table[flags], 0x91);
            assert_eq!(table[stride + flags], 0);
            assert_eq!(&table[base + 0x18..base + 0x1c], &[0; 4]);
            assert_eq!(&table[base + 0x20..base + 0x28], &[0x55; 8]);
            assert_eq!(&table[stride + base + 8..stride + base + 16], &[0; 8]);
            assert!(table[2 * stride..].iter().all(|&b| b == 0x55));
        }
    });
}

fn allocation_word(p: &[u8], offset: usize) -> u32 {
    u32::from_le_bytes(p[offset..offset + 4].try_into().unwrap())
}

fn from_private(p: &mut [u8; 0x24a]) -> DxgkAllocationInfo {
    let mut info: DxgkAllocationInfo = unsafe { core::mem::zeroed() };
    info.p_private_driver_data = p.as_mut_ptr().cast();
    info.private_driver_data_size = p.len() as u32;
    info
}

fn round_trip_standard(ctx: &mut WddmAdapterContext, p: &mut [u8; 0x24a], preferred: u32) {
    assert_eq!(&p[0xce..0xd6], &[0; 8]);
    let mut info = from_private(p);
    unsafe { create_allocation_record(ctx, &mut info) }.unwrap();
    unsafe { release_allocation_record(ctx, info.h_allocation) };
    if allocation_word(p, 0x1e6) == 5 {
        // 1418d1665 overrides the masks. 1418cfbd0 still walks the
        // original preferred selector, which is local-only in type 5.
        assert_eq!(info.supported_read_segment_set, 1 << (preferred - 1));
        assert_eq!(info.supported_write_segment_set, 1 << (preferred - 1));
        assert_eq!(info.preferred_segment, if preferred == 1 { 0 } else { 2 });
    } else {
        assert_eq!(info.preferred_segment & 0x1f, preferred);
    }
    assert_eq!(&p[0xce..0xd6], &(info.size as u64).to_le_bytes());
}

#[test]
fn standard_formats_have_separate_encoding_and_bit_count() {
    for (format, bits, code) in [
        (33, 0, 0x20),
        (0x3149_5441, 0, 0x40),
        (0x3249_5441, 0, 0x3f),
        (0x3154_5844, 16, 0x10),
        (0x3454_5844, 32, 0x12),
        (0x3554_5844, 32, 0x12),
        (27, 0, 0x42),
        (0, 0, 0x42),
        (116, 128, 0x2d),
        (u32::MAX, 0, 0x42),
    ] {
        assert_eq!(
            nv_win_core::surface::standard_format(format),
            (bits, code),
            "format {format:x}"
        );
    }
}

#[test]
fn standard_linear_gdi_selects_width_and_pitch_before_creation() {
    with_adapter(|ctx| {
        for (subtype, fmt, height, pitch, rows, size, usage, dim, bytes, code) in [
            (2, 21, 9, 256, 9, 0, 0x8000_2200, 3, 4, 4),
            (5, 23, 9, 128, 9, 0, 0x8000_2200, 3, 2, 2),
            (7, 0, 1, 33, 1, 33, 0x8100_8000, 1, 1, 0),
            (7, 21, 9, 256, 12, 3072, 0x8100_8000, 3, 4, 4),
        ] {
            let mut data = [33, height, fmt, subtype, 0, 0xa5a5, 0, 0, 0, 0];
            let mut p = [0x77; 0x24a];
            assert_eq!(call_standard(ctx, 4, 0, &mut data, &mut p), 0);
            assert_eq!(data[5], pitch);
            for (offset, expected) in [
                (0x20, usage),
                (0x24, dim),
                (0x6a, rows),
                (0x6e, bytes),
                (0x10e, pitch),
                (0x72, 0x40),
                (0x76, 0x40),
                (0x7a, 0x40),
                (0x112, size),
                (0x116, 0),
                (0x11a, 0),
                (0x11e, code),
                (0x1ca, size),
                (0x122, if subtype == 7 { 9 } else { 8 }),
                (0x1e6, 4),
            ] {
                assert_eq!(
                    allocation_word(&p, offset),
                    expected,
                    "GDI {subtype}, {fmt}, +{offset:x}"
                );
            }
            assert_eq!(p[0x13] & 1, u8::from(subtype == 5));
            assert_eq!(p[0x17] & 1, 1);
            round_trip_standard(ctx, &mut p, 1);
        }
    });
}

#[test]
fn standard_shadow_and_staging_derive_size_from_pitch_and_rows() {
    with_adapter(|ctx| {
        for (kind, idx, rows) in [(2, 3, 16), (3, 2, 9)] {
            let mut data = [33, 9, 21, 0, 0, 0, 0, 0, 0, 0];
            let mut p = [0; 0x24a];
            assert_eq!(call_standard(ctx, kind, 0, &mut data, &mut p), 0);
            assert_eq!(data[idx], 256);
            assert_eq!(allocation_word(&p, 0x6a), rows);
            assert_eq!(&p[0x112..0x11e], &[0; 12]);
            assert_eq!(allocation_word(&p, 0x1ca), 0);
            round_trip_standard(ctx, &mut p, 1);
        }
    });
}

#[test]
fn standard_type_five_uses_wide_size_and_explicit_segment() {
    with_adapter(|ctx| {
        for id in [1, 2] {
            let mut p = [0x77; 0x24a];
            let mut data = [0x20000, 0, 0, id, 0, 0, 0, 0, 0, 0];
            assert_eq!(call_standard(ctx, 5, 0, &mut data, &mut p), 0);
            for (offset, expected) in [
                (0x20, 0),
                (0x24, 0),
                (0x28, 0),
                (0x30, 8),
                (0x34, 4),
                (0x38, 1),
                (0x3c, 0),
                (0x40, 0),
                (0x6a, 4096),
                (0x6e, 0),
                (0x7e, id),
                (0x10e, 32),
                (0x112, 0),
                (0x116, 0x20000),
                (0x11a, 0),
                (0x1e6, 5),
            ] {
                assert_eq!(allocation_word(&p, offset), expected, "+{offset:x}");
            }
            assert_eq!(p[0x16] & 4, 4);
            assert_eq!(p[0x17] & 1, 1);
            round_trip_standard(ctx, &mut p, id);
        }
    });
}

#[test]
fn rejected_formats_and_gdi_types_do_not_publish_success() {
    with_adapter(|ctx| {
        for (kind, fmt, subtype) in [
            (1, 33, 0),
            (2, 0, 0),
            (4, 27, 1),
            (4, 21, 6),
            (4, 21, 0),
            (4, 21, 8),
        ] {
            let mut p = [0x77; 0x24a];
            let mut data = [33, 9, fmt, subtype, 0, 888, 0, 0, 0, 0];
            assert_eq!(
                call_standard(ctx, kind, 0, &mut data, &mut p),
                NtStatus::INVALID_PARAMETER.raw()
            );
            assert_eq!(data[5], 888);
            assert_eq!(allocation_word(&p, 0x1e6), 0);
            assert_eq!(p[0x17] & 1, 0);
        }
    });
}

#[test]
fn successful_allocations_own_separate_usage_hints() {
    with_adapter(|ctx| {
        let mut a = private_allocation([1; 3]);
        let mut b = private_allocation([2; 3]);
        let mut ai = from_private(&mut a);
        let mut bi = from_private(&mut b);
        unsafe {
            create_allocation_record(ctx, &mut ai).unwrap();
            create_allocation_record(ctx, &mut bi).unwrap();
            for info in [&ai, &bi] {
                assert!(!info.p_allocation_usage_hint.is_null());
                assert_eq!(info.p_allocation_usage_hint as usize % 8, 0);
                let bytes =
                    core::slice::from_raw_parts(info.p_allocation_usage_hint.cast::<u8>(), 0x28);
                assert_eq!(bytes, &[0u8; 0x28]);
            }
            assert_ne!(ai.p_allocation_usage_hint, bi.p_allocation_usage_hint);
            release_allocation_record(ctx, ai.h_allocation);
            release_allocation_record(ctx, bi.h_allocation);
        }
    });
}

#[test]
fn allocation_batch_failure_releases_prefix_after_serialization() {
    with_adapter(|ctx| {
        ctx.access.bind();
        let mut a = private_allocation([1; 3]);
        let mut b = private_allocation([2; 3]);
        b[6] = 0;
        let saved = b;
        let mut info = [from_private(&mut a), from_private(&mut b)];
        let mut batch: DxgkArgCreateAllocation = unsafe { core::mem::zeroed() };
        batch.num_allocations = 2;
        batch.p_allocation_info = info.as_mut_ptr();
        batch.flags = 1;
        assert_eq!(
            unsafe {
                dxgk_ddi_create_allocation(from_mut(ctx).cast(), from_mut(&mut batch).cast())
            },
            NtStatus::INVALID_PARAMETER.raw()
        );
        assert!(batch.h_resource.is_null());
        assert!(info[0].h_allocation.is_null());
        assert!(info[0].p_allocation_usage_hint.is_null());
        assert!(info[0].p_private_driver_data.is_null());
        assert_eq!(allocation_word(&a, 0x8a), 0x7810_0000);
        assert_eq!(allocation_word(&a, 0xce), info[0].size as u32);
        assert_eq!(b, saved);
        assert!(!info[1].p_private_driver_data.is_null());
    });
}

// Offline calls to the concrete layout constructed at 1418c1a74.
// The pitch may round up to 128 while the block grid remains 64-byte based.
#[test]
fn standard_2d_block_layout_matches_stock_height_dispatch() {
    with_adapter(|ctx| {
        for (width, height, format, shift, nx, ny, pitch, size) in [
            (33, 9, 21, 0, 3, 2, 256, 3072u64),
            (1920, 480, 21, 3, 120, 8, 7680, 3_932_160),
            (33, 512, 21, 4, 3, 4, 256, 98_304),
            (33, 513, 21, 4, 3, 5, 256, 122_880),
            (1920, 1080, 21, 4, 120, 9, 7680, 8_847_360),
            (4097, 513, 113, 4, 513, 5, 32896, 21_012_480),
            (16384, 16384, 116, 4, 4096, 128, 262144, 1u64 << 32),
        ] {
            for (kind, subtype, usage) in [
                (1, 0, 0x804),
                (4, 1, 0x8000_8011),
                (4, 3, 0x8000_0010),
                (4, 4, 0x8000_0010),
            ] {
                if kind == 4 && format == 116 {
                    continue;
                }
                let mut data = [width, height, format, subtype, 1, 0, 0, 0, 0, 0];
                let mut p = [0x99; 0x24a];
                assert_eq!(call_standard(ctx, kind, 0, &mut data, &mut p), 0);
                assert_eq!(allocation_word(&p, 0x11e) & 0x20000, 0x20000);
                assert_eq!(allocation_word(&p, 0x20), usage);
                assert_eq!(allocation_word(&p, 0x10e), pitch);
                assert_eq!(allocation_word(&p, 0x112), size as u32);
                assert_eq!(&p[0x146..0x14e], &size.to_le_bytes());
                for (i, expected) in [0, shift, 0, nx, ny, 1, 0, 0].into_iter().enumerate() {
                    assert_eq!(allocation_word(&p, 0x126 + 4 * i), expected);
                }
                if kind == 4 {
                    assert_eq!(data[5], 0);
                    assert_eq!([p[0x72], p[0x7a]], [3, 1]);
                }
                if size < 1u64 << 32 {
                    round_trip_standard(ctx, &mut p, 2);
                }
            }
        }
    });
}

#[test]
fn gdi_format_failure_can_follow_pitch_publication() {
    with_adapter(|ctx| {
        for (fmt, subtype, result, pitch) in [
            (26, 7, NtStatus::INVALID_PARAMETER.raw(), 128),
            (33, 7, 0, 33),
            (33, 2, NtStatus::INVALID_PARAMETER.raw(), 777),
            (26, 2, NtStatus::INVALID_PARAMETER.raw(), 128),
        ] {
            let mut p = [0x77; 0x24a];
            let mut data = [33, 1, fmt, subtype, 0, 777, 0, 0, 0, 0];
            assert_eq!(call_standard(ctx, 4, 0, &mut data, &mut p), result);
            assert_eq!(data[5], pitch);
            assert_eq!(p[0x17] & 1, u8::from(result == 0));
            assert_eq!(allocation_word(&p, 0x1e6), if result == 0 { 4 } else { 0 });
        }
    });
}

#[test]
fn standard_size_query_preserves_unrelated_fields() {
    with_adapter(|ctx| {
        let mut args = [4u64, 0, 0, 0x5555_5555_aaaa_aaaa, 0, 0x8888_8888_7777_7777];
        assert_eq!(
            unsafe {
                dxgk_ddi_get_standard_allocation_driver_data(
                    from_mut(ctx).cast(),
                    args.as_mut_ptr().cast(),
                )
            },
            0
        );
        assert_eq!(args[3], 0x5555_5555_0000_024a);
        assert_eq!(args[5], 0x8888_8888_7777_7777);
    });
}

#[test]
fn post_creation_serializes_unrounded_extent_and_normalized_selectors() {
    with_adapter(|ctx| {
        for wide in [true, false] {
            let mut p = private_allocation([8, 10, 8]);
            p[0x10..0x18].copy_from_slice(&(u64::from(wide) << 50).to_le_bytes());
            p[0x112..0x11e].fill(0);
            p[0x6a..0x6e].copy_from_slice(&11u32.to_le_bytes());
            p[0x10e..0x112].copy_from_slice(&128u32.to_le_bytes());
            let mut info = from_private(&mut p);
            unsafe { create_allocation_record(ctx, &mut info) }.unwrap();
            unsafe { release_allocation_record(ctx, info.h_allocation) };
            assert_eq!(info.size, 4096);
            assert_eq!(allocation_word(&p, 0x112), if wide { 0 } else { 1408 });
            assert_eq!(allocation_word(&p, 0x116), if wide { 1408 } else { 0 });
            assert_eq!(allocation_word(&p, 0x11a), 0);
            for seg in [0x72, 0x76, 0x7a] {
                assert_eq!(allocation_word(&p, seg), 2);
            }
            assert_eq!(allocation_word(&p, 0xce), 4096);
        }
    });
}

#[test]
fn layout_uses_packed_physical_pitch_and_preserves_generated_grid() {
    with_adapter(|ctx| {
        let mut p = [0u8; 0x24a];
        let mut data = [33, 9, 21, 60, 1, 0, 0, 0, 0, 0];
        assert_eq!(call_standard(ctx, 1, 0, &mut data, &mut p), 0);
        assert_eq!(allocation_word(&p, 0x10e), 256);
        let before = p;
        let mut info = from_private(&mut p);
        unsafe { create_allocation_record(ctx, &mut info) }.unwrap();
        unsafe { release_allocation_record(ctx, info.h_allocation) };
        assert_eq!(allocation_word(&p, 0x10e), 192);
        assert_eq!(allocation_word(&p, 0xca), 192);
        assert_eq!(&p[0x126..0x14e], &before[0x126..0x14e]);
    });
}

#[test]
fn recovery_counts_distinct_adapters_and_engines_without_consuming_them() {
    use nv_win_abi::wddm::{NVL_ESC_CLIENT_SIGNATURE, NVL_ESC_SIGNATURE, NVL_ESC_VERSION_1_2};
    let sample = |s: &mut RmServer, node: u32| {
        let mut packet = [0; 0x54];
        for (i, v) in [
            (0, NVL_ESC_SIGNATURE),
            (4, NVL_ESC_VERSION_1_2),
            (8, 0x54),
            (12, NVL_ESC_CLIENT_SIGNATURE),
            (16, 0x0100_002b),
            (48, u32::MAX),
            (52, node),
        ] {
            packet[i..i + 4].copy_from_slice(&v.to_le_bytes());
        }
        assert_eq!(s.dispatch_nvl_escape(None, &mut packet), Ok(84));
        [60, 64, 68, 72].map(|i| u32::from_le_bytes(packet[i..i + 4].try_into().unwrap()))
    };
    with_adapter(|ctx| {
        ctx.adapter.lifecycle = nv_win_core::gpu::AdapterLifecycle::Started;
        ctx.access.bind();
        let p = from_mut(ctx).cast();
        let mut trace = InterruptTrace::default();
        set_trace(ctx, &mut trace);
        let mut args = [1u32, 0, 0xabab];
        assert_eq!(
            unsafe { dxgk_ddi_reset_engine(p, args.as_mut_ptr().cast()) },
            0
        );
        assert_eq!(sample(&mut ctx.rm_server, 1), [0, 0, 10, 1]);
        assert_eq!(sample(&mut ctx.rm_server, 0), [0, 0, 10, 0]);
        assert_eq!(
            unsafe { dxgk_ddi_reset_hw_engine(p, args.as_mut_ptr().cast()) },
            NtStatus::UNSUCCESSFUL.raw()
        );
        assert_eq!(sample(&mut ctx.rm_server, 1), [0, 0, 10, 2]);
        assert_eq!(unsafe { dxgk_ddi_reset_from_timeout(p) }, 0);
        for _ in 0..2 {
            assert_eq!(sample(&mut ctx.rm_server, 1), [1, 0, 10, 2]);
        }
        assert_eq!(sample(&mut ctx.rm_server, 0), [1, 0, 10, 0]);
    });
    with_adapter(|ctx| assert_eq!(sample(&mut ctx.rm_server, 1), [0, 0, 10, 0]));
}

#[test]
fn collect_debug_info_rejects_absent_outer_arguments() {
    assert_eq!(
        unsafe { dxgk_ddi_collect_dbg_info(null_mut(), null_mut()) },
        NtStatus::UNSUCCESSFUL.raw()
    );
    with_adapter(|ctx| {
        assert_eq!(
            unsafe { dxgk_ddi_collect_dbg_info(from_mut(ctx).cast(), null_mut()) },
            NtStatus::UNSUCCESSFUL.raw()
        );
    });
}

#[test]
fn engine_reset_orders_physical_node_and_irql_and_preserves_rejected_outputs() {
    with_adapter(|ctx| {
        ctx.adapter.lifecycle = nv_win_core::gpu::AdapterLifecycle::Started;
        ctx.access.bind();
        let p = from_mut(ctx).cast();
        let nodes = nv_win_core::wddm_state::SCHEDULER_NODES;
        for (node, engine, irql, status) in [
            (nodes, 1, 2, NtStatus::NOT_SUPPORTED),
            (nodes, 0, 2, NtStatus::INVALID_PARAMETER),
            (0, 0, 2, NtStatus::UNSUCCESSFUL),
            (1, 1, 0, NtStatus::NOT_SUPPORTED),
            (u32::MAX, 0, 0, NtStatus::INVALID_PARAMETER),
        ] {
            let mut args = [node, engine, 0xaabb_ccdd];
            let before = args;
            crate::host::set_irql(irql);
            let legacy = unsafe { dxgk_ddi_reset_engine(p, args.as_mut_ptr().cast()) };
            let hw = unsafe { dxgk_ddi_reset_hw_engine(p, args.as_mut_ptr().cast()) };
            crate::host::set_irql(0);
            assert_eq!((legacy, hw, args), (status.raw(), status.raw(), before));
        }
    });
}

#[test]
fn diagnostics_sample_before_buffer_checks_and_only_publish_complete_records() {
    with_adapter(|ctx| {
        use nv_win_abi::wddm::{NVL_ESC_CLIENT_SIGNATURE, NVL_ESC_SIGNATURE, NVL_ESC_VERSION_1_2};
        let p = from_mut(ctx).cast();
        let mut b = [0xc5u8; 48];
        for length in [0usize, 31, 32, 48] {
            b.fill(0xc5);
            let ticks = 0x0102_0304_0506_0780u64 + length as u64;
            crate::host::set_ticks(ticks as i64);
            let mut args = [0x117usize, b.as_mut_ptr() as usize, length, 0];
            assert_eq!(
                unsafe { dxgk_ddi_collect_dbg_info(p, args.as_mut_ptr().cast()) },
                NtStatus::UNSUCCESSFUL.raw()
            );
            if length < 32 {
                assert_eq!(b, [0xc5; 48]);
            } else {
                assert_eq!(&b[..4], b"NVCD");
                assert_eq!(&b[20..28], &[0; 8]);
                assert_eq!(&b[length..], &[0xc5; 48][length..]);
            }
            let mut packet = [0; 0x54];
            for (i, v) in [
                (0, NVL_ESC_SIGNATURE),
                (4, NVL_ESC_VERSION_1_2),
                (8, 0x54),
                (12, NVL_ESC_CLIENT_SIGNATURE),
                (16, 0x0100_002b),
                (48, u32::MAX),
            ] {
                packet[i..i + 4].copy_from_slice(&v.to_le_bytes());
            }
            ctx.rm_server.recovery.clear();
            assert_eq!(ctx.rm_server.dispatch_nvl_escape(None, &mut packet), Ok(84));
            assert_eq!(&packet[76..84], &ticks.to_le_bytes());
        }
    });
}

#[derive(Default)]
struct InterruptTrace {
    delivered: usize,
    packets: std::vec::Vec<[u32; 6]>,
    tails: std::vec::Vec<[u64; 6]>,
    dpcs: usize,
    fail_sync: bool,
}

unsafe extern "system" fn run_at_interrupt(
    handle: Handle,
    callback: unsafe extern "system" fn(Pvoid) -> u8,
    data: Pvoid,
    _message: u32,
    returned: *mut u8,
) -> NtStatusRaw {
    if unsafe { (*handle.cast::<InterruptTrace>()).fail_sync } {
        return NtStatus::UNSUCCESSFUL.raw();
    }
    unsafe { *returned = callback(data) };
    NtStatus::SUCCESS.raw()
}

unsafe extern "system" fn capture_packet(handle: Handle, args: *mut DxgkArgCbNotifyInterruptData) {
    let p = unsafe { &*args };
    let trace = unsafe { &mut *handle.cast::<InterruptTrace>() };
    trace.tails.push(p.payload_tail);
    trace.packets.push([
        p.interrupt_type,
        p.submission_fence_id,
        p.node_ordinal,
        p.engine_ordinal,
        p._pad1,
        p.flags,
    ]);
}

unsafe extern "system" fn capture_dpc(handle: Handle) -> u8 {
    unsafe { (*handle.cast::<InterruptTrace>()).dpcs += 1 };
    1
}

fn set_trace(ctx: &mut WddmAdapterContext, trace: &mut InterruptTrace) {
    ctx.dxgk_interface.device_handle = from_mut(trace).cast();
    ctx.dxgk_interface.dxgk_cb_synchronize_execution = Some(run_at_interrupt);
    ctx.dxgk_interface.dxgk_cb_notify_interrupt = Some(capture_packet);
    ctx.dxgk_interface.dxgk_cb_queue_dpc = Some(capture_dpc);
}

fn submit_preempt(ctx: &mut WddmAdapterContext, node: u32, fence: u32) {
    let args = DxgkArgPreemptCommand {
        preemption_fence_id: fence,
        node_ordinal: node,
        engine_ordinal: 0,
        flags: 0,
    };
    assert_eq!(
        unsafe { dxgk_ddi_preempt_command(from_mut(ctx).cast(), &args) },
        0
    );
}

#[test]
fn preemption_is_acknowledged_once_and_cannot_retire_a_dma_submission() {
    // 621.01 140e2e7c0 / 140e2e4c0. On an idle lane, repeated or
    // stale requests cannot cause another interrupt. Notification
    // carries the last completed submission separately from the request.
    with_adapter(|ctx| {
        let mut trace = InterruptTrace::default();
        set_trace(ctx, &mut trace);
        for id in [0, 1, 1, 0, 2, 2] {
            submit_preempt(ctx, 2, id);
        }
        assert_eq!(trace.packets, [[2, 1, 0, 2, 0, 0], [2, 2, 0, 2, 0, 0]]);
        assert_eq!(trace.dpcs, 2);
        assert_eq!(ctx.wddm_state.last_completed_fence, 0);
    });
    with_adapter(|ctx| {
        let mut trace = InterruptTrace::default();
        set_trace(ctx, &mut trace);
        submit_preempt(ctx, 2, 1);
        submit_preempt(ctx, 0, 1);
        assert_eq!(trace.packets, [[2, 1, 0, 2, 0, 0], [2, 1, 0, 0, 0, 0]]);
        assert_eq!(trace.dpcs, 2);
    });
}

#[test]
fn failed_synchronization_preserves_request_and_resamples_completion() {
    with_adapter(|ctx| {
        let mut trace = InterruptTrace {
            fail_sync: true,
            ..Default::default()
        };
        set_trace(ctx, &mut trace);
        let i = gp_lane(2, 0).unwrap();
        ctx.lanes[i].submitted.store(48, Ordering::Release);
        ctx.lanes[i].completed.store(48, Ordering::Release);
        submit_preempt(ctx, 2, 6);
        assert_eq!(ctx.lanes[i].preemption.pending(), Some(6));
        assert_eq!(ctx.lanes[i].preemption.acknowledged(), 0);
        assert!(trace.packets.is_empty());
        trace.fail_sync = false;
        // Submit work between synchronize attempts. A preemption cannot
        // supply the missing DMA completion, including after a retry.
        ctx.lanes[i].submitted.store(49, Ordering::Release);
        assert!(!unsafe { service_preemption(ctx, i) });
        assert!(trace.packets.is_empty());
        // The synchronized high pass can now also confirm the pending
        // preemption after reporting the final DMA, before cleanup.
        emit_fence(ctx, 2, 49);
        assert!(!unsafe { service_preemption(ctx, i) });
        assert_eq!(ctx.lanes[i].preemption.pending(), None);
        assert_eq!(ctx.lanes[i].preemption.acknowledged(), 6);
        assert_eq!(trace.packets, [[1, 49, 2, 0, 0, 0], [2, 6, 49, 2, 0, 0]]);
        assert_eq!(trace.dpcs, 2);
    });
}

#[test]
fn queued_preemption_does_not_cross_lane_or_adapter_boundaries() {
    with_adapter(|ctx| {
        let mut trace = InterruptTrace::default();
        set_trace(ctx, &mut trace);
        let i = gp_lane(1, 0).unwrap();
        let other = gp_lane(1, 1).unwrap();
        ctx.lanes[i].queued.store(1, Ordering::Release);
        submit_preempt(ctx, 1, 6);
        ctx.lanes[other].preemption.request(9);
        assert!(unsafe { service_preemption(ctx, other) });
        assert_eq!(ctx.lanes[i].preemption.pending(), Some(6));
        assert_eq!(trace.packets, [[2, 9, 0, 1, 1, 0]]);
        ctx.lanes[i].queued.store(0, Ordering::Release);
        assert!(unsafe { service_preemption(ctx, i) });
        assert_eq!(trace.packets[1], [2, 6, 0, 1, 0, 0]);
        ctx.lanes[i].submitted.store(19, Ordering::Release);
        emit_fence(ctx, 1, 19);
        let mut query = QueryCurrentFence {
            node_ordinal: 1,
            engine_ordinal: 0,
            current_fence: 0,
        };
        assert_eq!(
            unsafe {
                dxgk_ddi_query_current_fence(from_mut(ctx).cast(), from_mut(&mut query).cast())
            },
            0
        );
        assert_eq!(query.current_fence, 19);
    });
    with_adapter(|ctx| {
        let mut query = QueryCurrentFence {
            node_ordinal: 1,
            engine_ordinal: 0,
            current_fence: u32::MAX,
        };
        assert_eq!(
            unsafe {
                dxgk_ddi_query_current_fence(from_mut(ctx).cast(), from_mut(&mut query).cast())
            },
            0
        );
        assert_eq!(query.current_fence, 0);
        let mut trace = InterruptTrace::default();
        set_trace(ctx, &mut trace);
        submit_preempt(ctx, 1, 6);
        assert_eq!(trace.packets, [[2, 6, 0, 1, 0, 0]]);
    });
}

fn enqueue_paging_fill(
    ctx: &mut WddmAdapterContext,
    c: &mut WddmContextWrapper,
    private: &mut [u8; paging::PRIVATE_SIZE],
    fence: u32,
) -> NtStatusRaw {
    ctx.access.bind();
    // VFIO 2472 DdiSubmitCommandVirtual WDLOG has the shape below.
    // The original bytes were absent, so exercise a synthetic GB202 fill.
    let mut page = PagingBytes([0; 1024]);
    let mut q = build_args(&mut page, private, c, 9);
    let mut allocation_data = private_allocation([2; 3]);
    allocation_data[0x6e] = 4;
    let a = registered_surface(ctx, &mut allocation_data);
    q.payload[0] = a as u64;
    q.payload[2] = 4096;
    q.payload[4] = 0x1_0040_0000;
    let status = build_paging_callback(ctx, &mut q);
    unsafe { release_allocation_record(ctx, a) };
    assert_eq!(status, 0);
    let size = q.p_dma_buffer as usize - page.0.as_ptr() as usize;
    assert_eq!(size, 84);
    let mut a: DxgkArgSubmitCommandVirtual = unsafe { core::mem::zeroed() };
    a.h_context = from_mut(c).cast();
    a.dma_buffer_virtual_address = q.dma_buffer_gpu_va;
    a.dma_buffer_size = size as u32;
    a.dma_buffer_private_data = private.as_mut_ptr().cast();
    a.dma_buffer_private_data_size = 0;
    a.submission_fence_id = fence;
    a.flags = 1;
    a.node_ordinal = c.node_ordinal;
    unsafe { dxgk_ddi_submit_command_virtual(from_mut(ctx).cast(), &a) }
}

#[test]
fn rejected_channel_releases_head_without_advancing_reported_fences() {
    // 140e3ad91, 140e3ae16 and 140e393cd. This intentionally removes
    // every channel. The guest dumps alone do not establish that cause.
    with_adapter(|ctx| {
        let mut trace = InterruptTrace::default();
        set_trace(ctx, &mut trace);
        ctx.hw_exec = unsafe { HwExecManager::alloc_uninit() };
        assert!(!ctx.hw_exec.is_null());
        let mut first = context(ctx);
        let mut paging = context(ctx);
        paging.handle += 1;
        paging.node_ordinal = 2;
        let mut first_private = [0u8; paging::PRIVATE_SIZE];
        let mut paging_private = [0u8; paging::PRIVATE_SIZE];
        assert_eq!(
            enqueue_paging_fill(ctx, &mut first, &mut first_private, 1),
            0
        );
        let index = gp_lane(2, 0).unwrap();
        ctx.lanes[index].submitted.store(48, Ordering::Release);
        ctx.lanes[index].completed.store(48, Ordering::Release);
        assert_eq!(
            enqueue_paging_fill(ctx, &mut paging, &mut paging_private, 49),
            0
        );
        assert_eq!(ctx.d3d_q_tail.load(Ordering::Acquire), 2);
        assert_eq!(ctx.d3d_q[1].pre_gp[0], 0x400000 | (21u64 << 42));
        ctx.gsp_lock.word.store(1, Ordering::Release);
        unsafe {
            service_deferred_submissions(ctx);
        }
        assert_eq!(ctx.d3d_q_head.load(Ordering::Acquire), 0);
        ctx.gsp_lock.word.store(0, Ordering::Release);
        unsafe {
            service_deferred_submissions(ctx);
        }
        unsafe { ExFreePoolWithTag(ctx.hw_exec.cast(), NVWIN_POOL_TAG) };
        ctx.hw_exec = null_mut();
        assert_eq!(ctx.d3d_q_head.load(Ordering::Acquire), 2);
        for (i, last) in [(0, 0), (index, 48)] {
            assert_eq!(ctx.lanes[i].queued.load(Ordering::Acquire), 0);
            assert_eq!(ctx.lanes[i].completed.load(Ordering::Acquire), last);
        }
        assert!(trace.packets.is_empty());
    });
}

// 621.47 141896065 marks a context whose root page table could not be
// set, and the submit worker refuses it (140e6239a -> 140e6210a). Work
// accepted before the mark cannot run: its fence is reported in order as
// faulted (type 9, the form of stock's 140e28260), never as completed.
#[test]
fn context_without_a_channel_faults_accepted_work_and_refuses_the_next() {
    check_accepted_work_fault(false);
}

#[test]
fn failed_lazy_sibling_faults_both_accepted_fences_and_refuses_the_next() {
    check_accepted_work_fault(true);
}

fn check_accepted_work_fault(lazy_sibling: bool) {
    with_adapter(|ctx| {
        let mut trace = InterruptTrace::default();
        set_trace(ctx, &mut trace);
        ctx.hw_exec = unsafe { HwExecManager::alloc_uninit() };
        assert!(!ctx.hw_exec.is_null());
        let device = ctx.wddm_state.create_device(0).unwrap();
        let mut c = context(ctx);
        c.handle = ctx.wddm_state.create_context(device, 0, 1).unwrap();
        let mut other = context(ctx);
        other.handle = ctx.wddm_state.create_context(device, 0, 1).unwrap();
        let mut private = [0u8; 0x40];
        let mut submit = |ctx: &mut WddmAdapterContext, c: &mut WddmContextWrapper, fence| {
            let mut a: DxgkArgSubmitCommandVirtual = unsafe { core::mem::zeroed() };
            a.h_context = from_mut(c).cast();
            a.dma_buffer_virtual_address = 0x400000;
            a.dma_buffer_size = 84;
            a.dma_buffer_private_data = private.as_mut_ptr().cast();
            a.dma_buffer_private_data_size = private.len() as u32;
            a.submission_fence_id = fence;
            unsafe { dxgk_ddi_submit_command_virtual(from_mut(ctx).cast(), &a) }
        };
        // Both submissions are accepted before the context is marked.
        assert_eq!(submit(ctx, &mut c, 1), 0);
        assert_eq!(submit(ctx, &mut c, 2), 0);
        assert!(!ctx.wddm_state.context_failed(c.handle));
        if lazy_sibling {
            // Both records need the same pending member. No GSP session
            // exists, so the first build fails and the second sees it.
            let ch = unsafe { &mut (*ctx.hw_exec).channels[0] };
            ch.in_use = true;
            ch.ready = true;
            ch.context_handle = c.handle;
            ch.num_siblings = 2;
            ch.lazy_pending = 6;
            for item in &mut ctx.d3d_q[..2] {
                item.sub_n = 2;
                item.sub_counts[1] = 1;
            }
        }
        unsafe {
            service_deferred_submissions(ctx);
        }
        if lazy_sibling {
            let ch = unsafe { &(*ctx.hw_exec).channels[0] };
            assert_eq!((ch.lazy_pending, ch.lazy_failed), (4, 2));
        }
        assert_eq!(ctx.d3d_q_head.load(Ordering::Acquire), 2);
        assert_eq!(ctx.lanes[0].queued.load(Ordering::Acquire), 0);
        assert_eq!(ctx.lanes[0].completed.load(Ordering::Acquire), 2);
        // No completion is reported for work that did not run.
        assert!(trace.packets.iter().all(|p| p[0] != 1));
        // DmaPageFaulted: the fence at +08h, no sequence number, no flag
        // (the fence is valid, no reset), no address, node and engine at
        // +30h/+34h, a device-specific error code at +3ch, no process.
        assert_eq!(trace.packets, [[9, 1, 0, 0, 0, 0], [9, 2, 0, 0, 0, 0]]);
        for tail in &trace.tails {
            assert_eq!(*tail, [0, 0, 0, 0, 0x21 << 32, 0]);
        }
        assert!(trace.dpcs >= 1);
        assert_eq!(ctx.tracking[0].outstanding(), 0);
        // The context is marked; nothing more is taken from it.
        assert!(ctx.wddm_state.context_failed(c.handle));
        let tail = ctx.d3d_q_tail.load(Ordering::Acquire);
        let sequences = ctx.gp_sequences;
        assert_eq!(submit(ctx, &mut c, 3), NtStatus::INVALID_PARAMETER.raw());
        assert_eq!(ctx.d3d_q_tail.load(Ordering::Acquire), tail);
        assert_eq!(ctx.gp_sequences, sequences);
        assert_eq!(ctx.tracking[0].outstanding(), 0);
        // Another context of the same device is not affected by the mark.
        assert!(!ctx.wddm_state.context_failed(other.handle));
        // The mark ends with the context.
        let handle = c.handle;
        let _ = ctx.wddm_state.destroy_context(handle);
        assert!(!ctx.wddm_state.context_failed(handle));
        unsafe { ExFreePoolWithTag(ctx.hw_exec.cast(), NVWIN_POOL_TAG) };
        ctx.hw_exec = null_mut();
    });
}

// Safety watchdog, stop load step 1: while submissions are refused, queued
// client work is reported as faulted in order and its context takes no
// more; when they are accepted again the context stays marked and another
// context is served as before.
#[test]
fn refused_submissions_fault_queued_client_work_and_mark_the_context() {
    with_adapter(|ctx| {
        let mut trace = InterruptTrace::default();
        set_trace(ctx, &mut trace);
        ctx.hw_exec = unsafe { HwExecManager::alloc_uninit() };
        assert!(!ctx.hw_exec.is_null());
        let device = ctx.wddm_state.create_device(0).unwrap();
        let mut c = context(ctx);
        c.handle = ctx.wddm_state.create_context(device, 0, 1).unwrap();
        let mut private = [0u8; 0x40];
        let mut submit = |ctx: &mut WddmAdapterContext, c: &mut WddmContextWrapper, fence| {
            let mut a: DxgkArgSubmitCommandVirtual = unsafe { core::mem::zeroed() };
            a.h_context = from_mut(c).cast();
            a.dma_buffer_virtual_address = 0x400000;
            a.dma_buffer_size = 84;
            a.dma_buffer_private_data = private.as_mut_ptr().cast();
            a.dma_buffer_private_data_size = private.len() as u32;
            a.submission_fence_id = fence;
            unsafe { dxgk_ddi_submit_command_virtual(from_mut(ctx).cast(), &a) }
        };
        let words = |ctx: &WddmAdapterContext| {
            let mut out = [0u8; oc::STATE_WORDS * 4];
            ctx.oc.report(&mut out).unwrap();
            // Blocked and refused: words 14 and 15 of the report.
            (
                u32::from_le_bytes(out[56..60].try_into().unwrap()),
                u32::from_le_bytes(out[60..64].try_into().unwrap()),
            )
        };
        assert_eq!(words(ctx), (0, 0));
        let mut rt = oc::Runtime::new();
        // Step 1 as the watchdog takes it: a lost sensor, a restore that cannot be done.
        let arming = oc::Arming {
            armed: true,
            limits: nv_win_core::gpu::oc_watchdog::Limits::DEFAULT,
            force: oc::FORCE_SENSOR_LOST,
        };
        for t in 0..8 {
            unsafe { rt.tick(ctx, 1000 + 100 * t, &arming) };
            if ctx.oc.blocked() {
                break;
            }
        }
        assert!(ctx.oc.blocked());
        // The submit call still accepts: the refusal is in order, at dispatch.
        assert_eq!(submit(ctx, &mut c, 1), 0);
        assert_eq!(submit(ctx, &mut c, 2), 0);
        unsafe {
            service_deferred_submissions(ctx);
        }
        assert_eq!(words(ctx), (1, 2));
        assert_eq!(trace.packets, [[9, 1, 0, 0, 0, 0], [9, 2, 0, 0, 0, 0]]);
        assert!(trace.packets.iter().all(|p| p[0] != 1));
        assert_eq!(ctx.tracking[0].outstanding(), 0);
        assert!(ctx.wddm_state.context_failed(c.handle));
        assert_eq!(submit(ctx, &mut c, 3), NtStatus::INVALID_PARAMETER.raw());
        // A restart of the device accepts work again; nothing is counted as refused then.
        ctx.oc.reset();
        let mut other = context(ctx);
        other.handle = ctx.wddm_state.create_context(device, 0, 1).unwrap();
        assert_eq!(submit(ctx, &mut other, 4), 0);
        unsafe {
            service_deferred_submissions(ctx);
        }
        assert_eq!(words(ctx), (0, 0));
        unsafe { rt.release() };
        unsafe { ExFreePoolWithTag(ctx.hw_exec.cast(), NVWIN_POOL_TAG) };
        ctx.hw_exec = null_mut();
    });
}

#[test]
fn failed_context_cannot_keep_queued_work_waiting_for_ring_space() {
    with_adapter(|ctx| {
        let mut trace = InterruptTrace::default();
        set_trace(ctx, &mut trace);
        ctx.hw_exec = unsafe { HwExecManager::alloc_uninit() };
        assert!(!ctx.hw_exec.is_null());
        let device = ctx.wddm_state.create_device(0).unwrap();
        let mut c = context(ctx);
        c.handle = ctx.wddm_state.create_context(device, 0, 1).unwrap();
        let ch = unsafe { &mut (*ctx.hw_exec).channels[0] };
        ch.in_use = true;
        ch.ready = true;
        ch.context_handle = c.handle;
        let mut arg: DxgkArgSubmitCommand = unsafe { core::mem::zeroed() };
        arg.h_context = from_mut(&mut c).cast();
        arg.dma_buffer_virtual_address = 0x400000;
        arg.dma_buffer_size = 84;
        arg.dma_buffer_submission_end_offset = 84;
        arg.submission_fence_id = 1;
        assert_eq!(
            unsafe { dxgk_ddi_submit_command(from_mut(ctx).cast(), &arg) },
            0
        );
        assert_eq!(ctx.d3d_q_tail.load(Ordering::Acquire), 1);
        ctx.wddm_state.fail_context(c.handle);
        unsafe { service_deferred_submissions(ctx) };
        assert_eq!(ctx.d3d_q_head.load(Ordering::Acquire), 1);
        assert_eq!(trace.packets, [[9, 1, 0, 0, 0, 0]]);
        assert_eq!(ctx.tracking[0].outstanding(), 0);
        // Legacy submit must return success even when it takes no work.
        let sequences = ctx.gp_sequences;
        arg.submission_fence_id = 2;
        assert_eq!(
            unsafe { dxgk_ddi_submit_command(from_mut(ctx).cast(), &arg) },
            0
        );
        assert_eq!(ctx.gp_sequences, sequences);
        assert_eq!(ctx.d3d_q_tail.load(Ordering::Acquire), 1);
        assert_eq!(ctx.wddm_state.commands_submitted, 1);
        assert_eq!(trace.packets.len(), 1);
        unsafe { ExFreePoolWithTag(ctx.hw_exec.cast(), NVWIN_POOL_TAG) };
        ctx.hw_exec = null_mut();
    });
}

#[test]
fn failed_submitter_faults_queued_redirect_without_marking_its_target() {
    with_adapter(|ctx| {
        let mut trace = InterruptTrace::default();
        set_trace(ctx, &mut trace);
        ctx.hw_exec = unsafe { HwExecManager::alloc_uninit() };
        assert!(!ctx.hw_exec.is_null());
        let device = ctx.wddm_state.create_device(0).unwrap();
        let mut c = context(ctx);
        c.handle = ctx.wddm_state.create_context(device, 0, 1).unwrap();
        let target = ctx.wddm_state.create_context(device, 0, 1).unwrap();
        let gp = GpContext {
            name: 7,
            ..Default::default()
        };
        assert!(ctx.wddm_state.bind_gp(target, gp));
        let mut private = [0u8; 0x168];
        private[..4].copy_from_slice(&nv_win_abi::wddm::NVL_ESC_SIGNATURE.to_le_bytes());
        private[0xc] = 0x28;
        private[0x18] = 1;
        private[0x20..0x28].copy_from_slice(&0x400000u64.to_le_bytes());
        private[0x28] = 0x20;
        private[0x164..].copy_from_slice(&gp.name.to_le_bytes());
        let mut arg: DxgkArgSubmitCommandVirtual = unsafe { core::mem::zeroed() };
        arg.h_context = from_mut(&mut c).cast();
        arg.dma_buffer_private_data = private.as_mut_ptr().cast();
        arg.dma_buffer_private_data_size = private.len() as u32;
        arg.submission_fence_id = 1;
        let submit = |ctx: &mut WddmAdapterContext| unsafe {
            dxgk_ddi_submit_command_virtual(from_mut(ctx).cast(), &arg)
        };
        assert_eq!(submit(ctx), 0);
        assert_eq!(ctx.d3d_q[0].ch, target);
        ctx.wddm_state.fail_context(c.handle);
        assert_eq!(submit(ctx), NtStatus::INVALID_PARAMETER.raw());
        unsafe { service_deferred_submissions(ctx) };
        assert_eq!(trace.packets, [[9, 1, 0, 0, 0, 0]]);
        assert!(!ctx.wddm_state.context_failed(target));
        unsafe { ExFreePoolWithTag(ctx.hw_exec.cast(), NVWIN_POOL_TAG) };
        ctx.hw_exec = null_mut();
    });
}

#[test]
fn rejection_legacy_nonempty_work_cannot_self_complete() {
    with_adapter(|ctx| {
        let mut trace = InterruptTrace::default();
        set_trace(ctx, &mut trace);
        ctx.hw_exec = unsafe { HwExecManager::alloc_uninit() };
        assert!(!ctx.hw_exec.is_null());
        let mut first = context(ctx);
        let mut arg: DxgkArgSubmitCommand = unsafe { core::mem::zeroed() };
        arg.h_context = from_mut(&mut first).cast();
        arg.dma_buffer_virtual_address = 0x400000;
        arg.dma_buffer_size = 84;
        arg.dma_buffer_submission_end_offset = 84;
        arg.submission_fence_id = 1;
        // 140de23a0 suppresses the dispatcher's return status.
        assert_eq!(
            unsafe { dxgk_ddi_submit_command(from_mut(ctx).cast(), &arg) },
            0
        );
        unsafe {
            service_deferred_submissions(ctx);
        }
        unsafe { ExFreePoolWithTag(ctx.hw_exec.cast(), NVWIN_POOL_TAG) };
        ctx.hw_exec = null_mut();
        assert!(trace.packets.is_empty(), "{:?}", trace.packets);
        assert_eq!(ctx.lanes[0].completed.load(Ordering::Acquire), 0);
    });
}

#[test]
fn rejection_preempt_respects_adapter_fifo_across_nodes() {
    with_adapter(|ctx| {
        let mut trace = InterruptTrace::default();
        set_trace(ctx, &mut trace);
        ctx.hw_exec = unsafe { HwExecManager::alloc_uninit() };
        assert!(!ctx.hw_exec.is_null());
        let mut first = context(ctx);
        let mut private = [0u8; paging::PRIVATE_SIZE];
        assert_eq!(enqueue_paging_fill(ctx, &mut first, &mut private, 1), 0);
        submit_preempt(ctx, 2, 7);
        ctx.gsp_lock.word.store(1, Ordering::Release);
        unsafe {
            service_deferred_submissions(ctx);
        }
        let premature = trace.packets.clone();
        ctx.gsp_lock.word.store(0, Ordering::Release);
        unsafe {
            service_deferred_submissions(ctx);
        }
        unsafe { ExFreePoolWithTag(ctx.hw_exec.cast(), NVWIN_POOL_TAG) };
        ctx.hw_exec = null_mut();
        assert!(premature.is_empty(), "{premature:?}");
        assert_eq!(ctx.d3d_q_head.load(Ordering::Acquire), 2);
        assert_eq!(trace.packets, [[2, 7, 0, 2, 0, 0]]);
        assert_eq!(trace.dpcs, 1);
    });
}

#[test]
fn queue_pressure_cannot_take_a_paging_batch_or_replace_preemption() {
    with_adapter(|ctx| {
        let mut trace = InterruptTrace::default();
        set_trace(ctx, &mut trace);
        ctx.hw_exec = unsafe { HwExecManager::alloc_uninit() };
        assert!(!ctx.hw_exec.is_null());
        let mut c = context(ctx);
        let mut private = [0u8; paging::PRIVATE_SIZE];
        ctx.d3d_q_tail
            .store(scheduler::DISPATCH_SLOTS as u32, Ordering::Release);
        assert_eq!(
            enqueue_paging_fill(ctx, &mut c, &mut private, 1),
            NtStatus::NO_MEMORY.raw()
        );
        submit_preempt(ctx, 2, 7);
        assert_eq!(ctx.lanes[16].preemption.pending(), None);
        assert_eq!(ctx.gp_sequences, [0; GP_LANES]);
        assert_eq!(ctx.tracking[0].outstanding(), 0);
        assert_eq!(
            ctx.d3d_q_tail.load(Ordering::Acquire),
            scheduler::DISPATCH_SLOTS as u32
        );
        // The first request did not steal the submitted private slice.
        ctx.d3d_q_head
            .store(scheduler::DISPATCH_SLOTS as u32, Ordering::Release);
        let mut a: DxgkArgSubmitCommandVirtual = unsafe { core::mem::zeroed() };
        a.h_context = from_mut(&mut c).cast();
        a.dma_buffer_virtual_address = 0x400000;
        a.dma_buffer_size = 84;
        a.dma_buffer_private_data = private.as_mut_ptr().cast();
        a.submission_fence_id = 1;
        a.flags = 1;
        assert_eq!(
            unsafe { dxgk_ddi_submit_command_virtual(from_mut(ctx).cast(), &a) },
            0
        );
        assert_eq!(ctx.d3d_q[0].sequence, 1);
        assert_eq!(ctx.tracking[0].outstanding(), 1);
        unsafe {
            service_deferred_submissions(ctx);
        }
        unsafe { ExFreePoolWithTag(ctx.hw_exec.cast(), NVWIN_POOL_TAG) };
        ctx.hw_exec = null_mut();
        assert_eq!(ctx.tracking[0].outstanding(), 0);
        assert!(trace.packets.is_empty());
    });
}

#[test]
fn tracking_requires_a_real_observed_record_after_a_fence_gap() {
    with_adapter(|ctx| {
        let mut trace = InterruptTrace::default();
        set_trace(ctx, &mut trace);
        ctx.hw_exec = unsafe { HwExecManager::alloc_uninit() };
        assert!(!ctx.hw_exec.is_null());
        let mut sem = 48u64;
        let mut c = context(ctx);
        let mut private = [0u8; paging::PRIVATE_SIZE];
        let lane = 0;
        ctx.lanes[lane].submitted.store(48, Ordering::Release);
        ctx.lanes[lane].completed.store(48, Ordering::Release);
        assert_eq!(enqueue_paging_fill(ctx, &mut c, &mut private, 49), 0);
        unsafe {
            service_deferred_submissions(ctx);
        }
        assert_eq!(ctx.tracking[lane].outstanding(), 0);
        let ch = unsafe { &mut (*ctx.hw_exec).channels[0] };
        ch.context_handle = c.handle;
        ch.in_use = true;
        ch.ready = true;
        ch.submitted_fence.store(57, Ordering::Release);
        ch.notified_fence.store(48, Ordering::Release);
        ch.stall_fence.store(57, Ordering::Release);
        ch.sem_cpu_va
            .store(from_mut(&mut sem) as u64, Ordering::Release);
        // A synthetic in-flight record represents a later publication.
        let ticket = accept_submission(
            &ctx.lanes[lane],
            &mut ctx.tracking[lane],
            2,
            57,
            c.handle,
            true,
        );
        ctx.tracking[lane].record(ticket).unwrap().issued = true;
        unsafe {
            service_deferred_submissions(ctx);
        }
        assert!(trace.packets.is_empty());
        assert_eq!(ctx.lanes[lane].completed.load(Ordering::Acquire), 48);
        // Synchronization fails once after the hardware observation.
        trace.fail_sync = true;
        unsafe {
            (*ctx.hw_exec).channels[0]
                .notified_fence
                .store(57, Ordering::Release);
        }
        unsafe {
            service_deferred_submissions(ctx);
        }
        // Failed entry must leave the observed record available. The
        // former last-fence path freed this slot before synchronization.
        assert_eq!(ctx.tracking[lane].outstanding(), 1);
        assert!(ctx.tracking[lane].record(ticket).unwrap().finished);
        assert!(trace.packets.is_empty());
        trace.fail_sync = false;
        unsafe {
            service_deferred_submissions(ctx);
        }
        unsafe {
            service_deferred_submissions(ctx);
        }
        unsafe { ExFreePoolWithTag(ctx.hw_exec.cast(), NVWIN_POOL_TAG) };
        ctx.hw_exec = null_mut();
        assert_eq!(ctx.tracking[lane].outstanding(), 0);
        assert_eq!(trace.packets, [[1, 57, 0, 0, 0, 0]]);
        assert_eq!(trace.dpcs, 1);
    });
}

#[test]
fn tracking_withdrawn_context_cannot_reach_a_replacement_channel() {
    with_adapter(|ctx| {
        let mut trace = InterruptTrace::default();
        set_trace(ctx, &mut trace);
        ctx.hw_exec = unsafe { HwExecManager::alloc_uninit() };
        assert!(!ctx.hw_exec.is_null());
        let mut c = context(ctx);
        let mut private = [0u8; paging::PRIVATE_SIZE];
        assert_eq!(enqueue_paging_fill(ctx, &mut c, &mut private, 1), 0);
        let ch = unsafe { &mut (*ctx.hw_exec).channels[0] };
        ch.context_handle = c.handle;
        ch.in_use = true;
        ch.ready = true;
        // Binding exists but ring storage is not available yet.
        unsafe {
            service_deferred_submissions(ctx);
        }
        assert_eq!(ctx.d3d_q_head.load(Ordering::Acquire), 0);
        assert_eq!(ctx.tracking[0].outstanding(), 1);
        ctx.tracking[0].withdraw(c.handle);
        unsafe {
            service_deferred_submissions(ctx);
        }
        unsafe { ExFreePoolWithTag(ctx.hw_exec.cast(), NVWIN_POOL_TAG) };
        ctx.hw_exec = null_mut();
        assert_eq!(ctx.d3d_q_head.load(Ordering::Acquire), 1);
        assert_eq!(ctx.tracking[0].outstanding(), 0);
        assert_eq!(ctx.lanes[0].completed.load(Ordering::Acquire), 0);
        assert!(trace.packets.is_empty());
    });
}

#[test]
fn synchronized_notification_requires_the_observed_record() {
    with_adapter(|ctx| {
        let mut trace = InterruptTrace::default();
        set_trace(ctx, &mut trace);
        ctx.lanes[0].completed.store(48, Ordering::Release);
        let t = stage_completion(ctx, 0, 49, false);
        stage_completion(ctx, 0, 57, true);
        run_completion(ctx, 0);
        assert!(trace.packets.is_empty());
        assert_eq!(ctx.lanes[0].completed.load(Ordering::Acquire), 48);
        trace.fail_sync = true;
        ctx.tracking[0].record(t).unwrap().finished = true;
        run_completion(ctx, 0);
        let high = ctx.tracking[0].cursors();
        assert_eq!((high.processed, high.cleaned, high.outstanding), (0, 0, 2));
        assert!(!ctx.dpc.pending());
        assert!(ctx.tracking[0].record(t).unwrap().private_present);
        assert!(trace.packets.is_empty());
        trace.fail_sync = false;
        run_completion(ctx, 0);
        run_completion(ctx, 0);
        assert_eq!(trace.packets, [[1, 49, 0, 0, 0, 0], [1, 57, 0, 0, 0, 0]]);
        assert_eq!(trace.dpcs, 1);
        assert_eq!(ctx.tracking[0].outstanding(), 0);
    });
}

#[test]
fn dispatcher_wrap_does_not_reactivate_an_overwritten_request() {
    with_adapter(|ctx| {
        let mut trace = InterruptTrace::default();
        set_trace(ctx, &mut trace);
        ctx.hw_exec = unsafe { HwExecManager::alloc_uninit() };
        assert!(!ctx.hw_exec.is_null());
        ctx.d3d_q_head.store(u32::MAX, Ordering::Release);
        ctx.d3d_q_tail.store(u32::MAX, Ordering::Release);
        let mut c = context(ctx);
        let mut private = [0u8; paging::PRIVATE_SIZE];
        assert_eq!(enqueue_paging_fill(ctx, &mut c, &mut private, 1), 0);
        submit_preempt(ctx, 2, 6);
        let args = DxgkArgPreemptCommand {
            preemption_fence_id: 7,
            node_ordinal: 2,
            engine_ordinal: 0,
            flags: 3,
        };
        assert_eq!(
            unsafe { dxgk_ddi_preempt_command(from_mut(ctx).cast(), &args) },
            0
        );
        assert_eq!(ctx.d3d_q_tail.load(Ordering::Acquire), 2);
        assert_eq!(ctx.d3d_q[0].fence_id, 6);
        assert_eq!(ctx.d3d_q[1].preempt_flags, 3);
        assert_eq!(ctx.lanes[16].preemption.pending(), Some(7));
        assert!(!unsafe { service_preemption(ctx, 16) });
        assert!(trace.packets.is_empty());
        unsafe {
            service_deferred_submissions(ctx);
        }
        unsafe { ExFreePoolWithTag(ctx.hw_exec.cast(), NVWIN_POOL_TAG) };
        ctx.hw_exec = null_mut();
        assert_eq!(ctx.d3d_q_head.load(Ordering::Acquire), 2);
        assert_eq!(trace.packets, [[2, 7, 0, 2, 0, 0]]);
        assert_eq!(trace.dpcs, 1);
    });
}

#[test]
fn legacy_channel_without_ring_storage_cannot_report_an_observation() {
    with_adapter(|ctx| {
        let mut trace = InterruptTrace::default();
        set_trace(ctx, &mut trace);
        ctx.hw_exec = unsafe { HwExecManager::alloc_uninit() };
        assert!(!ctx.hw_exec.is_null());
        let mut c = context(ctx);
        let ch = unsafe { &mut (*ctx.hw_exec).channels[0] };
        ch.in_use = true;
        ch.ready = true;
        ch.context_handle = c.handle;
        let mut arg: DxgkArgSubmitCommand = unsafe { core::mem::zeroed() };
        arg.h_context = from_mut(&mut c).cast();
        arg.dma_buffer_virtual_address = 0x400000;
        arg.dma_buffer_size = 84;
        arg.dma_buffer_submission_end_offset = 84;
        arg.submission_fence_id = 1;
        assert_eq!(
            unsafe { dxgk_ddi_submit_command(from_mut(ctx).cast(), &arg) },
            0
        );
        assert_eq!(ctx.d3d_q_tail.load(Ordering::Acquire), 1);
        assert_eq!(ctx.d3d_q_head.load(Ordering::Acquire), 0);
        unsafe { ExFreePoolWithTag(ctx.hw_exec.cast(), NVWIN_POOL_TAG) };
        ctx.hw_exec = null_mut();
        assert!(trace.packets.is_empty(), "{:?}", trace.packets);
        assert_eq!(ctx.lanes[0].completed.load(Ordering::Acquire), 0);
    });
}

#[test]
fn physical_caps_preserve_storage_and_report_the_actual_paging_mode() {
    // 621.01 14195259f..269a, single member, WDDM 2.6. Firmware and
    // GSP are absent. Exercise all byte stores and guard the tail.
    with_adapter(|ctx| {
        let handle = 0x12345678abcdu64;
        ctx.dxgk_interface.device_handle = handle as Handle;
        for fill in [0, 1, 8, 0xaa, 0xff] {
            let mut out = [fill; 32];
            assert_eq!(segment_query(ctx, 15, &mut out), 0);
            let mut expected = [fill; 32];
            expected[..2].copy_from_slice(&9u16.to_le_bytes());
            expected[2..4].copy_from_slice(&5u16.to_le_bytes());
            expected[8..16].copy_from_slice(&handle.to_le_bytes());
            expected[16] = (fill & !1) | 6;
            assert_eq!(out, expected);
        }
    });
}

#[test]
fn physical_caps_only_write_the_conditional_vpr_dword_on_success() {
    with_adapter(|ctx| {
        let mut out = [0x51; 32];
        ctx.vpr_setting = 1;
        assert_eq!(
            segment_query(ctx, 15, &mut out[..23]),
            NtStatus::INVALID_PARAMETER.raw()
        );
        assert_eq!(out, [0x51; 32]);
        assert_eq!(segment_query(ctx, 15, &mut out), 0);
        assert_eq!(&out[16..24], &[0x5e, 0x51, 0x51, 0x51, 5, 0, 0, 0]);
        assert_eq!(&out[24..], [0x51; 8]);
        ctx.vpr_setting = 2;
        out.fill(0x51);
        assert_eq!(segment_query(ctx, 15, &mut out[..20]), 0);
        assert_eq!(
            &out[16..24],
            &[0x56, 0x51, 0x51, 0x51, 0x51, 0x51, 0x51, 0x51]
        );
        let mut member = 1u32;
        let mut q: DxgkArgQueryAdapterInfo = unsafe { core::mem::zeroed() };
        q.r#type = 15;
        q.input_data = from_mut(&mut member).cast();
        q.input_data_size = 4;
        q.output_data = out.as_mut_ptr().cast();
        q.output_data_size = 32;
        out.fill(0x99);
        assert_eq!(
            unsafe { dxgk_ddi_query_adapter_info(from_mut(ctx).cast(), &mut q) },
            NtStatus::INVALID_PARAMETER.raw()
        );
        q.input_data = null_mut();
        assert_eq!(
            unsafe { dxgk_ddi_query_adapter_info(from_mut(ctx).cast(), &mut q) },
            NtStatus::INVALID_PARAMETER.raw()
        );
        assert_eq!(out, [0x99; 32]);
    });
}

fn context_info_example(flags: u32, expected: u32) {
    with_adapter(move |ctx| {
        ctx.platform.os.build = 26300;
        ctx.preemption_caps.bits = (1 << 0x2d) | (1 << 0x32);
        let mut dev = WddmDeviceWrapper {
            opens: allocation::Device::new(0),
            adapter: from_mut(ctx),
            handle: ctx.wddm_state.create_device(0).unwrap(),
        };
        let mut arg: DxgkArgCreateContext = unsafe { core::mem::zeroed() };
        arg.flags = flags;
        arg.node_ordinal = if flags & 1 != 0 { 2 } else { 0 };
        arg.engine_affinity = 1;
        let result = unsafe { dxgk_ddi_create_context(from_mut(&mut dev).cast(), &mut arg) };
        assert_eq!(result, 0);
        assert!(!arg.h_context.is_null());
        let size = arg.context_info.dma_buffer_private_data_size;
        assert_eq!(unsafe { dxgk_ddi_destroy_context(arg.h_context) }, 0);
        assert_eq!(size, expected);
    });
}

#[test]
fn system_context_reserves_the_paging_private_block() {
    context_info_example(1, paging::PRIVATE_SIZE as u32);
}

#[test]
fn non_system_context_uses_the_same_build_specific_private_size() {
    context_info_example(4, 0x1190);
}

fn ordinary_payload() -> [u8; 0xdf5] {
    let mut p = [0u8; 0xdf5];
    p[..4].copy_from_slice(&0x4e56_4441u32.to_le_bytes());
    p[6] = 1;
    p[8..12].copy_from_slice(&0xdf5u32.to_le_bytes());
    p[0x0c..0x10].copy_from_slice(&0x4e56_4458u32.to_le_bytes());
    p[0x10] = 2;
    p[0x14] = 8;
    p[0x20] = 1;
    p[0xd6f..0xdc2].fill(0xa5);
    p[0xdc1] = 0;
    p
}

#[test]
fn private_creation_never_manufactures_channel_identifiers() {
    with_adapter(|ctx| {
        let mut dev = WddmDeviceWrapper {
            opens: allocation::Device::new(0),
            adapter: from_mut(ctx),
            handle: ctx.wddm_state.create_device(0).unwrap(),
        };
        let mut arg: DxgkArgCreateContext = unsafe { core::mem::zeroed() };
        let mut data = ordinary_payload();
        arg.engine_affinity = 1;
        arg.flags = 4;
        arg.private_driver_data = data.as_mut_ptr().cast();
        arg.private_driver_data_size = data.len() as u32;
        arg.context_info.paging_companion_node_id = 0xabcdef01;
        arg.context_info.reserved = 0x11223344;
        arg.context_info.caps = 0x100;
        let result = unsafe { dxgk_ddi_create_context(from_mut(&mut dev).cast(), &mut arg) };
        assert_eq!(result, 0);
        assert_eq!(unsafe { dxgk_ddi_destroy_context(arg.h_context) }, 0);
        let mut expected = ordinary_payload();
        expected[0xd70..0xd98].fill(0);
        expected[0xd80..0xd84].copy_from_slice(&1u32.to_le_bytes());
        expected[0xd90..0xd98].copy_from_slice(&0x0000_00ff_f900_0000u64.to_le_bytes());
        // 0xd98..0xdac is preserved untouched by 1418d9f30.
        expected[0xdac..0xdb0].copy_from_slice(&0x8000u32.to_le_bytes());
        expected[0xdb0..0xdb4].fill(0xff);
        expected[0xdb4..0xdc1].fill(0);
        assert_eq!(&data[0xd6f..0xdc2], &expected[0xd6f..0xdc2]);
        assert_eq!(arg.context_info.paging_companion_node_id, 0xabcdef01);
        assert_eq!(arg.context_info.reserved, 0x11223344);
        assert_eq!(arg.context_info.caps, 0x101);
    });
}

#[test]
fn context_shape_fails_before_publishing_a_handle_or_channel() {
    with_adapter(|ctx| {
        let mut dev = WddmDeviceWrapper {
            opens: allocation::Device::new(0),
            adapter: from_mut(ctx),
            handle: ctx.wddm_state.create_device(0).unwrap(),
        };
        for (n, offset, value) in [
            (0xdb4usize, 0x10, 2),
            (0xdf5, 6, 2),
            (0xdf5, 0x10, 1),
            (0xdf5, 0xdf1, 3),
        ] {
            let mut arg: DxgkArgCreateContext = unsafe { core::mem::zeroed() };
            let mut data = ordinary_payload();
            data[offset] = value;
            let before = data;
            arg.engine_affinity = 1;
            arg.flags = 4;
            arg.private_driver_data = data.as_mut_ptr().cast();
            arg.private_driver_data_size = n as u32;
            let result = unsafe { dxgk_ddi_create_context(from_mut(&mut dev).cast(), &mut arg) };
            if result == 0 {
                unsafe { dxgk_ddi_destroy_context(arg.h_context) };
            }
            assert_eq!(result, NtStatus::NO_MEMORY.raw());
            assert!(arg.h_context.is_null());
            assert_eq!(data, before);
        }
    });
}

#[test]
fn private_context_capability_choice_belongs_to_the_device() {
    with_adapter(|ctx| {
        for first in [false, true] {
            let mut dev = WddmDeviceWrapper {
                opens: allocation::Device::new(0),
                adapter: from_mut(ctx),
                handle: ctx.wddm_state.create_device(0).unwrap(),
            };
            for b in [first, first, !first, first] {
                let mut arg: DxgkArgCreateContext = unsafe { core::mem::zeroed() };
                let mut data = ordinary_payload();
                data[0x15] = if b { 0x40 } else { 0 };
                let before = data;
                arg.engine_affinity = 1;
                arg.flags = 4;
                arg.private_driver_data = data.as_mut_ptr().cast();
                arg.private_driver_data_size = data.len() as u32;
                arg.context_info.caps = 0x80;
                let result =
                    unsafe { dxgk_ddi_create_context(from_mut(&mut dev).cast(), &mut arg) };
                if result == 0 {
                    assert_eq!(unsafe { dxgk_ddi_destroy_context(arg.h_context) }, 0);
                }
                if b == first {
                    assert_eq!(result, 0);
                } else {
                    assert_eq!(result, NtStatus::NO_MEMORY.raw());
                    assert!(arg.h_context.is_null());
                    assert_eq!(data, before);
                }
                assert_eq!(arg.context_info.caps, 0x81 | (u32::from(first) << 1));
            }
            let _ = ctx.wddm_state.destroy_device(dev.handle);
        }
    });
}

#[test]
fn ordinary_virtual_addressing_preserves_dma_capacity_and_clears_lists() {
    with_adapter(|ctx| {
        let mut dev = WddmDeviceWrapper {
            opens: allocation::Device::new(0),
            adapter: from_mut(ctx),
            handle: ctx.wddm_state.create_device(0).unwrap(),
        };
        for (requested, expected) in [
            (0, 0x3000),
            (1, 1),
            (0x2fff, 0x2fff),
            (0x3000, 0x3000),
            (0x3001u32, 0x3000),
        ] {
            let mut arg: DxgkArgCreateContext = unsafe { core::mem::zeroed() };
            let mut data = ordinary_payload();
            data[0x24..0x28].copy_from_slice(&requested.to_le_bytes());
            data[0x28..0x30].fill(7);
            arg.flags = 4;
            arg.engine_affinity = 1;
            arg.private_driver_data = data.as_mut_ptr().cast();
            arg.private_driver_data_size = data.len() as u32;
            let status = unsafe { dxgk_ddi_create_context(from_mut(&mut dev).cast(), &mut arg) };
            assert_eq!(status, 0);
            assert_eq!(unsafe { dxgk_ddi_destroy_context(arg.h_context) }, 0);
            let out = arg.context_info;
            assert_eq!(
                (out.dma_buffer_size, out.dma_buffer_segment_set),
                (expected, 1)
            );
            assert_eq!(
                (out.allocation_list_size, out.patch_location_list_size),
                (0, 0)
            );
        }
    });
}

#[test]
fn context_dispatch_rejection_keeps_the_callers_handle() {
    with_adapter(|ctx| {
        let mut dev = WddmDeviceWrapper {
            opens: allocation::Device::new(0),
            adapter: from_mut(ctx),
            handle: ctx.wddm_state.create_device(0).unwrap(),
        };
        for (node, flags) in [(0, 0x10), (9, 4), (u32::MAX, 4)] {
            let mut arg: DxgkArgCreateContext = unsafe { core::mem::zeroed() };
            arg.node_ordinal = node;
            arg.flags = flags;
            arg.engine_affinity = 1;
            let original = from_mut(&mut dev).cast();
            arg.h_context = original;
            let result = unsafe { dxgk_ddi_create_context(original, &mut arg) };
            if result == 0 {
                unsafe { dxgk_ddi_destroy_context(arg.h_context) };
            }
            assert_eq!(result, NtStatus::NO_MEMORY.raw());
            assert_eq!(arg.h_context, original);
        }
    });
}

#[test]
fn system_context_uses_physical_not_logical_ownership() {
    with_adapter(|ctx| {
        let mut dev = WddmDeviceWrapper {
            opens: allocation::Device::new(0),
            adapter: from_mut(ctx),
            handle: ctx.wddm_state.create_device(0).unwrap(),
        };
        let mut contexts = [core::ptr::null_mut(); 2];
        for node in [0usize, 1] {
            let mut arg: DxgkArgCreateContext = unsafe { core::mem::zeroed() };
            arg.node_ordinal = node as u32;
            arg.flags = 5;
            arg.engine_affinity = 1;
            assert_eq!(
                unsafe { dxgk_ddi_create_context(from_mut(&mut dev).cast(), &mut arg) },
                0
            );
            let c = unsafe { &*arg.h_context.cast::<WddmContextWrapper>() };
            assert_eq!(ctx.wddm_state.system_context(), Some(c.handle));
            assert_eq!(ctx.wddm_state.context_count(), node as u32 + 1);
            contexts[node] = arg.h_context;
        }
        for c in contexts {
            assert_eq!(unsafe { dxgk_ddi_destroy_context(c) }, 0);
            assert_eq!(ctx.wddm_state.system_context(), None);
        }
        assert_eq!(ctx.wddm_state.context_count(), 0);
    });
}

#[test]
fn ordinary_context_honors_legacy_build_and_unmodified_caps() {
    with_adapter(|ctx| {
        let mut dev = WddmDeviceWrapper {
            opens: allocation::Device::new(0),
            adapter: from_mut(ctx),
            handle: ctx.wddm_state.create_device(0).unwrap(),
        };
        ctx.platform.os.build = 0x4501;
        let mut arg: DxgkArgCreateContext = unsafe { core::mem::zeroed() };
        arg.flags = 5;
        arg.engine_affinity = 1;
        arg.context_info.caps = 0x8002;
        assert_eq!(
            unsafe { dxgk_ddi_create_context(from_mut(&mut dev).cast(), &mut arg) },
            0
        );
        assert_eq!(unsafe { dxgk_ddi_destroy_context(arg.h_context) }, 0);
        assert_eq!(arg.context_info.dma_buffer_private_data_size, 0x1198);
        assert_eq!(arg.context_info.caps, 0x8003);
    });
}

#[test]
fn ordinary_private_peer_lookup_is_independent_of_group_mode() {
    with_adapter(|ctx| {
        let device = ctx.wddm_state.create_device(0).unwrap();
        let other = ctx.wddm_state.create_device(0).unwrap();
        let mut dev = WddmDeviceWrapper {
            opens: allocation::Device::new(0),
            adapter: from_mut(ctx),
            handle: device,
        };
        let request = |dev: &mut WddmDeviceWrapper, node: u32, name: u32, peer: Option<u32>| {
            let mut arg: DxgkArgCreateContext = unsafe { core::mem::zeroed() };
            let mut data = ordinary_payload();
            data[0x20..0x24].copy_from_slice(&name.to_le_bytes());
            if let Some(wanted) = peer {
                data[0x15] |= 0x80;
                data[0xd54..0xd58].copy_from_slice(&wanted.to_le_bytes());
            }
            arg.engine_affinity = 1;
            arg.flags = 4;
            arg.node_ordinal = node;
            arg.private_driver_data = data.as_mut_ptr().cast();
            arg.private_driver_data_size = data.len() as u32;
            let before = data;
            let result = unsafe { dxgk_ddi_create_context(from_mut(dev).cast(), &mut arg) };
            if result == 0 {
                assert!(!arg.h_context.is_null());
                Some(arg.h_context)
            } else {
                assert_eq!(result, NtStatus::NO_MEMORY.raw());
                assert!(arg.h_context.is_null());
                assert_eq!(before, data);
                None
            }
        };
        let release = |c| assert_eq!(unsafe { dxgk_ddi_destroy_context(c) }, 0);
        assert!(request(&mut dev, 0, 2, Some(10)).is_none());
        let first = request(&mut dev, 0, 10, None).unwrap();
        dev.handle = other;
        assert!(request(&mut dev, 0, 2, Some(10)).is_none());
        dev.handle = device;
        assert!(request(&mut dev, 1, 2, Some(10)).is_none());
        release(request(&mut dev, 0, 2, Some(10)).unwrap());
        let second = request(&mut dev, 0, 10, None).unwrap();
        assert!(request(&mut dev, 0, 2, Some(10)).is_none());
        release(second);
        release(request(&mut dev, 0, 2, Some(10)).unwrap());
        release(first);
        assert!(request(&mut dev, 0, 2, Some(10)).is_none());
        assert_eq!(ctx.wddm_state.context_count(), 0);
    });
}

#[test]
fn private_role_and_source_rejections_do_not_publish_or_latch() {
    with_adapter(|ctx| {
        let mut dev = WddmDeviceWrapper {
            opens: allocation::Device::new(0),
            adapter: from_mut(ctx),
            handle: ctx.wddm_state.create_device(0).unwrap(),
        };
        for (at, value) in [(0x18, 8), (0x18, 16), (0xd64, 2), (0x14, 2), (0x14, 0)] {
            let mut arg: DxgkArgCreateContext = unsafe { core::mem::zeroed() };
            let mut data = ordinary_payload();
            data[at] = value;
            let before = data;
            arg.engine_affinity = 1;
            arg.flags = 4;
            arg.private_driver_data = data.as_mut_ptr().cast();
            arg.private_driver_data_size = data.len() as u32;
            arg.context_info.caps = 0x82;
            let result = unsafe { dxgk_ddi_create_context(from_mut(&mut dev).cast(), &mut arg) };
            if result == 0 {
                unsafe { dxgk_ddi_destroy_context(arg.h_context) };
            }
            assert_eq!(result, NtStatus::NO_MEMORY.raw());
            assert!(arg.h_context.is_null());
            assert_eq!(arg.context_info.caps, 0x82);
            assert_eq!(ctx.wddm_state.context_count(), 0);
            assert_eq!(data, before);
        }
        assert!(ctx.wddm_state.select_context_cap(dev.handle, true));
    });
}

#[test]
fn reset_rejects_an_accepted_but_unissued_paging_record() {
    // 140e36ea8 and 140e37613 reject the same outstanding record
    // before the mapped-progress and group recovery phases.
    with_adapter(|ctx| {
        ctx.adapter.lifecycle = nv_win_core::gpu::AdapterLifecycle::Started;
        ctx.access.bind();
        let mut trace = InterruptTrace::default();
        set_trace(ctx, &mut trace);
        ctx.hw_exec = unsafe { HwExecManager::alloc_uninit() };
        assert!(!ctx.hw_exec.is_null());
        let mut c = context(ctx);
        c.node_ordinal = 2;
        let mut private = [0u8; paging::PRIVATE_SIZE];
        ctx.lanes[16].completed.store(48, Ordering::Release);
        ctx.lanes[16].submitted.store(48, Ordering::Release);
        crate::host::set_ticks(12345);
        assert_eq!(enqueue_paging_fill(ctx, &mut c, &mut private, 49), 0);
        ctx.lanes[16].preemption.request(6);
        let mut arg = [2u32, 0, 0xa5a5a5a5];
        let result =
            unsafe { dxgk_ddi_reset_engine(from_mut(ctx).cast(), arg.as_mut_ptr().cast()) };
        let result_tuple = (
            result,
            arg[2],
            ctx.lanes[16].completed.load(Ordering::Acquire),
            ctx.lanes[16].preemption.pending(),
        );
        unsafe { ExFreePoolWithTag(ctx.hw_exec.cast(), NVWIN_POOL_TAG) };
        ctx.hw_exec = null_mut();
        assert_eq!(
            result_tuple,
            (NtStatus::NOT_SUPPORTED.raw(), 0xa5a5a5a5, 48, Some(6))
        );
        assert_eq!(ctx.tracking[16].outstanding(), 1);
        assert_eq!(ctx.d3d_q_head.load(Ordering::Acquire), 0);
        assert!(trace.packets.is_empty());
    });
}

fn reset_preserves_device_observations(engine: bool) {
    with_adapter(|ctx| {
        ctx.adapter.lifecycle = nv_win_core::gpu::AdapterLifecycle::Started;
        ctx.access.bind();
        let mut trace = InterruptTrace::default();
        set_trace(ctx, &mut trace);
        ctx.hw_exec = unsafe { HwExecManager::alloc_uninit() };
        assert!(!ctx.hw_exec.is_null());
        let mut sem = 48u64;
        let ch = unsafe { &mut (*ctx.hw_exec).channels[0] };
        ch.in_use = true;
        ch.ready = true;
        ch.node_ordinal = 2;
        ch.context_handle = 7;
        ch.sem_cpu_va
            .store(from_mut(&mut sem) as u64, Ordering::Release);
        ch.submitted_fence.store(51, Ordering::Release);
        ch.notified_fence.store(48, Ordering::Release);
        ctx.lanes[16].completed.store(48, Ordering::Release);
        ctx.lanes[16].submitted.store(48, Ordering::Release);
        // Unissued work also exists. No recovery backend in this fixture.
        for i in 1..=3 {
            accept_submission(&ctx.lanes[16], &mut ctx.tracking[16], i, 48 + i, 7, true);
        }
        let mut arg = [2u32, 0, 0xdeadbeef];
        if engine {
            unsafe {
                dxgk_ddi_reset_engine(from_mut(ctx).cast(), arg.as_mut_ptr().cast());
            }
        } else {
            unsafe {
                dxgk_ddi_reset_from_timeout(from_mut(ctx).cast());
            }
        }
        let observed = unsafe {
            (*ctx.hw_exec).channels[0]
                .notified_fence
                .load(Ordering::Acquire)
        };
        unsafe { ExFreePoolWithTag(ctx.hw_exec.cast(), NVWIN_POOL_TAG) };
        ctx.hw_exec = null_mut();
        assert_eq!(
            (
                sem,
                observed,
                ctx.lanes[16].completed.load(Ordering::Acquire)
            ),
            (48, Some(48), 48)
        );
        assert!(trace.packets.is_empty());
    });
}

#[test]
fn engine_reset_does_not_produce_gpu_completion() {
    reset_preserves_device_observations(true);
}

#[test]
fn adapter_reset_does_not_produce_gpu_completion() {
    reset_preserves_device_observations(false);
}

#[test]
fn synchronized_engine_reset_does_not_consume_work_on_sync_failure() {
    with_adapter(|ctx| {
        ctx.adapter.lifecycle = nv_win_core::gpu::AdapterLifecycle::Started;
        ctx.access.bind();
        let mut trace = InterruptTrace::default();
        set_trace(ctx, &mut trace);
        trace.fail_sync = true;
        ctx.lanes[0].preemption.request(14);
        let mut args = [0u32, 0, 0xabcd];
        let status =
            unsafe { dxgk_ddi_reset_engine(from_mut(ctx).cast(), args.as_mut_ptr().cast()) };
        assert_eq!(status, NtStatus::UNSUCCESSFUL.raw());
        assert_eq!(args[2], 0xabcd);
        assert_eq!(ctx.lanes[0].preemption.pending(), Some(14));
        assert!(trace.packets.is_empty());
    });
}

#[test]
fn idle_engine_reset_acknowledges_without_interrupt_even_without_a_channel() {
    with_adapter(|ctx| {
        ctx.adapter.lifecycle = nv_win_core::gpu::AdapterLifecycle::Started;
        ctx.access.bind();
        let mut trace = InterruptTrace::default();
        set_trace(ctx, &mut trace);
        ctx.lanes[0].preemption.request(17);
        ctx.lanes[8].preemption.request(11);
        let mut arg = [0u32, 0, 0xabcd];
        let status =
            unsafe { dxgk_ddi_reset_engine(from_mut(ctx).cast(), arg.as_mut_ptr().cast()) };
        assert_eq!((status, arg[2]), (0, 0));
        assert_eq!(ctx.lanes[0].preemption.pending(), None);
        assert_eq!(ctx.lanes[0].preemption.acknowledged(), 17);
        assert_eq!(ctx.lanes[8].preemption.pending(), Some(11));
        assert!(trace.packets.is_empty());
        assert_eq!(trace.dpcs, 0);
    });
}

#[test]
fn admitted_paging_has_a_private_snapshot_without_a_false_issue_timestamp() {
    with_adapter(|ctx| {
        ctx.adapter.lifecycle = nv_win_core::gpu::AdapterLifecycle::Started;
        ctx.access.bind();
        ctx.hw_exec = unsafe { HwExecManager::alloc_uninit() };
        let mut c = context(ctx);
        c.policy.class = 0;
        c.node_ordinal = 2;
        let mut private = [0u8; paging::PRIVATE_SIZE];
        crate::host::set_ticks(12345);
        assert_eq!(enqueue_paging_fill(ctx, &mut c, &mut private, 49), 0);
        let snapshot = *ctx.tracking[16].front().unwrap();
        unsafe { ExFreePoolWithTag(ctx.hw_exec.cast(), NVWIN_POOL_TAG) };
        ctx.hw_exec = null_mut();
        assert_eq!((snapshot.sequence, snapshot.fence), (1, 49));
        assert_eq!((snapshot.enqueue_ticks, snapshot.issue_ticks), (12345, 0));
        assert_eq!(
            (
                snapshot.private_kind,
                snapshot.context_mode,
                snapshot.channel_flags
            ),
            (0, 0, 4)
        );
        assert!(!snapshot.issued);
    });
}

#[test]
fn missing_hw_reset_provider_never_reports_success() {
    with_adapter(|ctx| {
        ctx.adapter.lifecycle = nv_win_core::gpu::AdapterLifecycle::Started;
        ctx.access.bind();
        let mut arg = [0u32, 0, 0x5555];
        assert_eq!(
            unsafe { dxgk_ddi_reset_hw_engine(from_mut(ctx).cast(), arg.as_mut_ptr().cast()) },
            NtStatus::UNSUCCESSFUL.raw()
        );
        assert_eq!(arg[2], 0x5555);
    });
}

#[test]
fn dependent_mask_contains_the_entire_affected_graphics_group() {
    with_adapter(|ctx| {
        for (node, expected) in [(0, 0x19), (1, 2), (2, 4), (3, 0x19), (4, 0x19)] {
            for engine in [0, 1, 0xffff_ffff] {
                let mut args = QueryDependentEngineGroup {
                    node_ordinal: node,
                    engine_ordinal: engine,
                    dependent_node_ordinal_mask: u64::MAX,
                };
                assert_eq!(
                    unsafe {
                        dxgk_ddi_query_dependent_engine_group(
                            from_mut(ctx).cast(),
                            from_mut(&mut args).cast(),
                        )
                    },
                    0
                );
                assert_eq!(
                    (
                        args.node_ordinal,
                        args.engine_ordinal,
                        args.dependent_node_ordinal_mask
                    ),
                    (node, engine, expected)
                );
            }
        }
    });
}

#[test]
fn engine_status_preserves_reserved_bits_and_uses_the_oldest_pending_issue() {
    with_adapter(|ctx| {
        let lane = gp_lane(2, 0).unwrap();
        let ticket = accept_submission(&ctx.lanes[lane], &mut ctx.tracking[lane], 1, 49, 7, true);
        let r = ctx.tracking[lane].record(ticket).unwrap();
        r.channel = 0x1234;
        r.issued = true;
        r.issue_ticks = 1000;
        let next = accept_submission(&ctx.lanes[lane], &mut ctx.tracking[lane], 2, 50, 7, true);
        let r = ctx.tracking[lane].record(next).unwrap();
        r.channel = 0x1234;
        r.issued = true;
        r.issue_ticks = 10_000_000;
        for (node, ticks, ok) in [
            (2, 20_000_999, 1),
            (2, 20_001_000, 0),
            (2, 30_000_000, 0),
            (1, 30_000_000, 1),
        ] {
            crate::host::set_ticks(ticks);
            let mut args = [node, 0, 0xa5a5_aaaau32 | (1 - ok)];
            assert_eq!(
                unsafe {
                    dxgk_ddi_query_engine_status(from_mut(ctx).cast(), args.as_mut_ptr().cast())
                },
                0
            );
            assert_eq!(args, [node, 0, 0xa5a5_aaaa | ok]);
        }
    });
}

fn reset_with_queued_work(whole_adapter: bool) {
    with_adapter(|ctx| {
        ctx.adapter.lifecycle = nv_win_core::gpu::AdapterLifecycle::Started;
        ctx.access.bind();
        let mut trace = InterruptTrace::default();
        set_trace(ctx, &mut trace);
        ctx.preemption_caps.bits |= 1 << 0x2d;
        ctx.hw_exec = unsafe { HwExecManager::alloc_uninit() };
        assert!(!ctx.hw_exec.is_null());
        let mut c = context(ctx);
        c.policy.class = 0;
        c.node_ordinal = 2;
        let mut private = [0u8; paging::PRIVATE_SIZE];
        let i = 16;
        let ticket = accept_submission(&ctx.lanes[i], &mut ctx.tracking[i], 1, 48, 7, true);
        assert!(ctx.tracking[i].begin_issue(ticket, 7, 4000));
        assert!(ctx.tracking[i].end_issue(ticket, true));
        assert_eq!(ctx.tracking[i].retire(|_| false), Some(48));
        ctx.gp_sequences[i] = 1;
        ctx.lanes[i].completed.store(48, Ordering::Release);
        crate::host::set_ticks(12345);
        assert_eq!(enqueue_paging_fill(ctx, &mut c, &mut private, 49), 0);
        ctx.lanes[i].preemption.request(6);
        let mut arg = [2u32, 0, 0xdeadbeef];
        let status = if whole_adapter {
            unsafe { dxgk_ddi_reset_from_timeout(from_mut(ctx).cast()) }
        } else {
            unsafe { dxgk_ddi_reset_engine(from_mut(ctx).cast(), arg.as_mut_ptr().cast()) }
        };
        let cursors = ctx.tracking[i].cursors();
        let record = ctx.tracking[i].front().copied();
        unsafe { ExFreePoolWithTag(ctx.hw_exec.cast(), NVWIN_POOL_TAG) };
        ctx.hw_exec = null_mut();
        assert_eq!(status, 0);
        assert_eq!(ctx.lanes[i].preemption.pending(), None);
        assert_eq!(ctx.lanes[i].preemption.acknowledged(), 6);
        assert_eq!(ctx.d3d_q_tail.load(Ordering::Acquire), 1);
        assert_eq!(
            ctx.d3d_q_head.load(Ordering::Acquire),
            u32::from(whole_adapter)
        );
        assert_eq!(
            ctx.lanes[i].queued.load(Ordering::Acquire),
            u32::from(!whole_adapter)
        );
        assert_eq!(
            (cursors.processed, cursors.submitted, cursors.cleaned),
            (1 + u32::from(whole_adapter), 2, 2)
        );
        assert_eq!((cursors.fence, cursors.issued_fence), (48, 48));
        if whole_adapter {
            assert!(record.is_none());
            assert!(!ctx.lanes[i].tracked.load(Ordering::Acquire));
        } else {
            assert_eq!(arg[2], 48);
            let r = record.unwrap();
            assert_eq!((r.sequence, r.fence, r.flags, r.issued), (2, 49, 0, false));
            assert!(ctx.tracking[i].begin_issue(1, 9, 13000));
        }
        assert_eq!(ctx.lanes[i].completed.load(Ordering::Acquire), 48);
        assert!(trace.packets.is_empty());
    });
}

#[test]
fn engine_equal_fences_do_not_cancel_the_deferred_record() {
    reset_with_queued_work(false)
}

#[test]
fn adapter_clean_up_discards_deferred_work_and_acknowledges_preemption() {
    reset_with_queued_work(true)
}

#[test]
fn active_dma_requires_recovery_before_cleanup() {
    with_adapter(|ctx| {
        ctx.adapter.lifecycle = nv_win_core::gpu::AdapterLifecycle::Started;
        ctx.access.bind();
        let mut trace = InterruptTrace::default();
        set_trace(ctx, &mut trace);
        let ticket = accept_submission(&ctx.lanes[0], &mut ctx.tracking[0], 1, 3, 7, true);
        assert!(ctx.tracking[0].begin_issue(ticket, 7, 10));
        assert!(ctx.tracking[0].end_issue(ticket, false));
        let mut arg = [0u32, 0, 0xabc];
        let engine =
            unsafe { dxgk_ddi_reset_engine(from_mut(ctx).cast(), arg.as_mut_ptr().cast()) };
        let whole = unsafe { dxgk_ddi_reset_from_timeout(from_mut(ctx).cast()) };
        assert_ne!(engine, 0);
        assert_ne!(whole, 0);
        assert!(ctx.tracking[0].unresolved_dma());
        assert_eq!(ctx.lanes[0].completed.load(Ordering::Acquire), 0);
        assert!(trace.packets.is_empty());
    })
}

#[test]
fn adapter_reset_never_releases_a_stuck_paging_channel_or_works_without_gsp() {
    with_adapter(|ctx| {
        ctx.adapter.lifecycle = nv_win_core::gpu::AdapterLifecycle::Started;
        ctx.access.bind();
        ctx.hw_exec = unsafe { HwExecManager::alloc_uninit() };
        assert!(!ctx.hw_exec.is_null());
        let arg = from_mut(ctx).cast();
        // A hung client channel, but no GSP session to release it in.
        let ch = unsafe { &mut (*ctx.hw_exec).channels[0] };
        ch.in_use = true;
        ch.context_handle = 0xc000_0002;
        ch.node_ordinal = 0;
        ch.submitted_fence.store(7, Ordering::Release);
        ch.notified_fence.store(6, Ordering::Release);
        assert_eq!(
            unsafe { dxgk_ddi_reset_from_timeout(arg) },
            NtStatus::UNSUCCESSFUL.raw()
        );
        assert!(unsafe { &*ctx.hw_exec }.channels[0].in_use);
        // A stuck paging channel always refuses, whatever else is hung,
        // even with a GSP session to release channels in.
        ctx.gsp_session = unsafe { GspRuntimeSession::alloc_uninit() };
        assert!(!ctx.gsp_session.is_null());
        let paging = unsafe { &mut (*ctx.hw_exec).channels[1] };
        paging.in_use = true;
        paging.context_handle = 0xc000_0001;
        paging.node_ordinal = nv_win_core::wddm_state::PAGING_NODE;
        paging.submitted_fence.store(3, Ordering::Release);
        paging.notified_fence.store(2, Ordering::Release);
        let result = unsafe { dxgk_ddi_reset_from_timeout(arg) };
        let (client, stuck) = {
            let hw = unsafe { &*ctx.hw_exec };
            (hw.channels[0].in_use, hw.channels[1].in_use)
        };
        unsafe { GspRuntimeSession::destroy(ctx.gsp_session) };
        ctx.gsp_session = null_mut();
        unsafe { ExFreePoolWithTag(ctx.hw_exec.cast(), NVWIN_POOL_TAG) };
        ctx.hw_exec = null_mut();
        assert_eq!(result, NtStatus::UNSUCCESSFUL.raw());
        assert!(client && stuck);
    })
}

#[test]
fn adapter_reset_quarantines_a_hung_channel_that_is_not_released() {
    with_adapter(|ctx| {
        ctx.adapter.lifecycle = nv_win_core::gpu::AdapterLifecycle::Started;
        ctx.access.bind();
        ctx.hw_exec = unsafe { HwExecManager::alloc_uninit() };
        assert!(!ctx.hw_exec.is_null());
        ctx.gsp_session = unsafe { GspRuntimeSession::alloc_uninit() };
        assert!(!ctx.gsp_session.is_null());
        // A hung client channel whose GSP-RM release cannot succeed here.
        // The reset detaches its context and quarantines the slot instead
        // of refusing: a refusal is bugcheck 0x116 (issue 277).
        let ch = unsafe { &mut (*ctx.hw_exec).channels[0] };
        ch.in_use = true;
        ch.context_handle = 0xc000_0002;
        ch.node_ordinal = 0;
        ch.submitted_fence.store(7, Ordering::Release);
        ch.notified_fence.store(6, Ordering::Release);
        let arg = from_mut(ctx).cast();
        let result = unsafe { dxgk_ddi_reset_from_timeout(arg) };
        let state = |hw: &HwExecManager| {
            (
                hw.channels[0].in_use,
                hw.channels[0].stuck,
                hw.channels[0].context_handle,
                hw.channels[0].stuck_context,
                hw.channels[0].submitted_fence.load(Ordering::Acquire)
                    != hw.channels[0].notified_fence.load(Ordering::Acquire),
            )
        };
        let first = state(unsafe { &*ctx.hw_exec });
        // The measured order: DestroyContext already quarantined the
        // channel, so the reset sees no pending work. It tries the release
        // again, still cannot finish it, and succeeds all the same.
        let again = unsafe { dxgk_ddi_reset_from_timeout(arg) };
        let second = state(unsafe { &*ctx.hw_exec });
        unsafe { GspRuntimeSession::destroy(ctx.gsp_session) };
        ctx.gsp_session = null_mut();
        unsafe { ExFreePoolWithTag(ctx.hw_exec.cast(), NVWIN_POOL_TAG) };
        ctx.hw_exec = null_mut();
        assert_eq!(first, (true, true, 0, 0xc000_0002, false));
        assert_eq!(second, first);
        assert_eq!((result, again), (0, 0));
    })
}

/// A quarantined channel is tried again from the completion thread: early
/// after a recovery event of the firmware, otherwise on the fallback time,
/// and no more than `STUCK_RETRIES` times per quarantine.
#[test]
fn the_completion_thread_retries_a_quarantined_channel_after_the_recovery_event() {
    use crate::hw_exec::{
        STUCK_PEEK_US, STUCK_RETRIES, STUCK_RETRY_AFTER_EVENT_US, STUCK_RETRY_FALLBACK_US,
    };
    with_adapter(|ctx| {
        ctx.adapter.lifecycle = nv_win_core::gpu::AdapterLifecycle::Started;
        ctx.access.bind();
        ctx.hw_exec = unsafe { HwExecManager::alloc_uninit() };
        assert!(!ctx.hw_exec.is_null());
        ctx.gsp_session = unsafe { GspRuntimeSession::alloc_uninit() };
        assert!(!ctx.gsp_session.is_null());
        let hw = unsafe { &mut *ctx.hw_exec };
        // Nothing quarantined: nothing scheduled, the tick does nothing.
        unsafe { stuck_retry_tick(ctx, u64::MAX / 2) };
        assert_eq!(hw.stuck_retry_at_us.load(Ordering::Acquire), 0);
        let ch = &mut hw.channels[0];
        ch.in_use = true;
        ch.context_handle = 0xc000_0002;
        ch.node_ordinal = 4;
        let gsp = unsafe { &mut *ctx.gsp_session };
        // The release cannot finish (no usable session): quarantine.
        unsafe { hw.destroy_channel(Some(gsp), &mut ctx.bar0_map, 0, 0xc000_0002) };
        assert_eq!(hw.stuck_channels(), 1);
        let at = hw.stuck_retry_at_us.load(Ordering::Acquire);
        let t0 = at - STUCK_RETRY_FALLBACK_US;
        assert!(at != 0);
        assert_eq!(hw.stuck_retry_left.load(Ordering::Acquire), STUCK_RETRIES);
        // Before the time, with no recovery event: no try.
        unsafe { stuck_retry_tick(ctx, t0 + 1) };
        assert_eq!(hw.stuck_retry_at_us.load(Ordering::Acquire), at);
        assert_eq!(hw.stuck_retry_left.load(Ordering::Acquire), STUCK_RETRIES);
        // The event queue is not looked at again within the peek interval.
        gsp.rc_events = gsp.rc_events.wrapping_add(1);
        unsafe { stuck_retry_tick(ctx, t0 + 2) };
        assert_eq!(hw.stuck_retry_at_us.load(Ordering::Acquire), at);
        // The firmware's recovery event is seen: the try moves up.
        let seen = t0 + 1 + STUCK_PEEK_US;
        unsafe { stuck_retry_tick(ctx, seen) };
        let early = hw.stuck_retry_at_us.load(Ordering::Acquire);
        assert_eq!(early, seen + STUCK_RETRY_AFTER_EVENT_US);
        assert_eq!(hw.stuck_retry_left.load(Ordering::Acquire), STUCK_RETRIES);
        // A held device guard postpones the try to the next pass.
        let held = GspLockGuard::acquire(unsafe { &*(&raw const ctx.gsp_lock) });
        unsafe { stuck_retry_tick(ctx, early) };
        assert_eq!(hw.stuck_retry_at_us.load(Ordering::Acquire), early);
        drop(held);
        // The try: still not released here, so the next one is scheduled.
        unsafe { stuck_retry_tick(ctx, early) };
        assert_eq!(hw.stuck_channels(), 1);
        assert_eq!(
            hw.stuck_retry_left.load(Ordering::Acquire),
            STUCK_RETRIES - 1
        );
        let mut next = hw.stuck_retry_at_us.load(Ordering::Acquire);
        assert_eq!(next, early + STUCK_RETRY_FALLBACK_US);
        // The tries are bounded; after the last nothing is scheduled and
        // the next timeout reset or device stop tries.
        let mut tries = 1;
        while next != 0 {
            unsafe { stuck_retry_tick(ctx, next) };
            tries += 1;
            assert!(tries <= STUCK_RETRIES);
            next = hw.stuck_retry_at_us.load(Ordering::Acquire);
        }
        assert_eq!(tries, STUCK_RETRIES);
        assert_eq!(hw.stuck_retry_left.load(Ordering::Acquire), 0);
        assert_eq!(hw.stuck_channels(), 1);
        unsafe { stuck_retry_tick(ctx, u64::MAX / 2) };
        assert_eq!(hw.stuck_retry_at_us.load(Ordering::Acquire), 0);
        // A new quarantine gets its own tries; a release ends them.
        let ch = &mut hw.channels[1];
        ch.in_use = true;
        ch.context_handle = 0xc000_0003;
        ch.node_ordinal = 4;
        unsafe { hw.destroy_channel(Some(gsp), &mut ctx.bar0_map, 0, 0xc000_0003) };
        assert_eq!(hw.stuck_channels(), 2);
        let at = hw.stuck_retry_at_us.load(Ordering::Acquire);
        assert_eq!(hw.stuck_retry_left.load(Ordering::Acquire), STUCK_RETRIES);
        hw.channels[0].in_use = false;
        hw.channels[1].in_use = false;
        unsafe { stuck_retry_tick(ctx, at) };
        assert_eq!(hw.stuck_retry_at_us.load(Ordering::Acquire), 0);
        assert_eq!(hw.stuck_retry_left.load(Ordering::Acquire), 0);
        unsafe { GspRuntimeSession::destroy(ctx.gsp_session) };
        ctx.gsp_session = null_mut();
        unsafe { ExFreePoolWithTag(ctx.hw_exec.cast(), NVWIN_POOL_TAG) };
        ctx.hw_exec = null_mut();
    })
}

/// Issue 277 as measured on 2602, in the shared-group layout: the direct
/// context is destroyed first and its channel stays as the holder of the
/// group (`HwOrphan`); the compute node hangs; DestroyContext of the
/// compute context cannot release its channel (the stop times out); then
/// Windows resets from the timeout. The reset must succeed, and the member
/// and its holder must both stay out of use.
#[test]
fn adapter_reset_succeeds_over_a_quarantined_member_of_a_shared_group() {
    for holder_busy in [false, true] {
        with_adapter(|ctx| {
            ctx.adapter.lifecycle = nv_win_core::gpu::AdapterLifecycle::Started;
            ctx.access.bind();
            ctx.hw_exec = unsafe { HwExecManager::alloc_uninit() };
            assert!(!ctx.hw_exec.is_null());
            // A session that cannot release anything: every release fails,
            // as it does when the stop of the hung channel times out.
            ctx.gsp_session = unsafe { GspRuntimeSession::alloc_uninit() };
            assert!(!ctx.gsp_session.is_null());
            let hw = unsafe { &mut *ctx.hw_exec };
            let (host, guest) = (2usize, 5usize);
            for (slot, context, node, guest_of) in
                [(host, 0x10u32, 3u32, 0u16), (guest, 0x20, 4, 3)]
            {
                let c = &mut hw.channels[slot];
                c.in_use = true;
                c.ready = true;
                c.context_handle = context;
                c.node_ordinal = node;
                c.tsg_handle = 0x700;
                c.chan_handle = 0x701 + slot as u32;
                c.guest_of = guest_of;
            }
            if holder_busy {
                hw.channels[host]
                    .submitted_fence
                    .store(9, Ordering::Release);
                hw.channels[host].notified_fence.store(4, Ordering::Release);
            }
            let gsp = unsafe { &mut *ctx.gsp_session };
            // DestroyContext direct: the holder is kept.
            unsafe { hw.destroy_channel(Some(gsp), &mut ctx.bar0_map, 0, 0x10) };
            assert!(hw.channels[host].in_use && hw.channels[host].orphan);
            assert_eq!(hw.channels[host].holder_stuck, holder_busy);
            // Node 4 hangs (`HwHung`), then DestroyContext compute: the
            // release does not finish and the channel is quarantined. It
            // is still a member, so the holder stays.
            hw.channels[guest]
                .submitted_fence
                .store(7, Ordering::Release);
            hw.channels[guest]
                .notified_fence
                .store(6, Ordering::Release);
            hw.channels[guest].hung_logged.store(1, Ordering::Release);
            unsafe { hw.destroy_channel(Some(gsp), &mut ctx.bar0_map, 0, 0x20) };
            let g = &hw.channels[guest];
            assert!(g.in_use && g.stuck && !g.unfinished());
            assert_eq!(
                (g.context_handle, g.stuck_context, g.guest_of),
                (0, 0x20, 3)
            );
            assert!(hw.has_guests(host) && hw.channels[host].in_use);
            // The timeout reset: no refusal (a refusal is bugcheck 0x116).
            let arg = from_mut(ctx).cast();
            let result = unsafe { dxgk_ddi_reset_from_timeout(arg) };
            let again = unsafe { dxgk_ddi_reset_from_timeout(arg) };
            let hw = unsafe { &mut *ctx.hw_exec };
            let h = &hw.channels[host];
            let state = (
                h.in_use,
                h.orphan,
                // A holder with hung work of its own was taken by the reset
                // and quarantined with its member; an idle one is left as
                // the holder it was.
                h.stuck,
                h.holder_stuck,
                h.unfinished(),
                hw.channels[guest].in_use && hw.channels[guest].stuck,
                hw.has_guests(host),
                hw.channels[host].may_host(0),
            );
            for c in hw.channels.iter_mut() {
                c.in_use = false;
            }
            unsafe { GspRuntimeSession::destroy(ctx.gsp_session) };
            ctx.gsp_session = null_mut();
            unsafe { ExFreePoolWithTag(ctx.hw_exec.cast(), NVWIN_POOL_TAG) };
            ctx.hw_exec = null_mut();
            assert_eq!((result, again), (0, 0), "holder_busy {holder_busy}");
            assert_eq!(
                state,
                (true, true, holder_busy, false, false, true, true, false),
                "holder_busy {holder_busy}"
            );
        })
    }
}

#[test]
fn adapter_reset_releases_records_of_destroyed_contexts() {
    with_adapter(|ctx| {
        ctx.adapter.lifecycle = nv_win_core::gpu::AdapterLifecycle::Started;
        ctx.access.bind();
        let ticket = accept_submission(&ctx.lanes[0], &mut ctx.tracking[0], 1, 3, 0x11, true);
        assert!(ctx.tracking[0].begin_issue(ticket, 7, 10));
        assert!(ctx.tracking[0].end_issue(ticket, false));
        let arg = from_mut(ctx).cast();
        // A live context's issued record still refuses the reset.
        assert_eq!(
            unsafe { dxgk_ddi_reset_from_timeout(arg) },
            NtStatus::UNSUCCESSFUL.raw()
        );
        ctx.tracking[0].withdraw(0x11);
        // Withdrawn, but its channel release failed: still refuses.
        ctx.hw_exec = unsafe { HwExecManager::alloc_uninit() };
        assert!(!ctx.hw_exec.is_null());
        let ch = unsafe { &mut (*ctx.hw_exec).channels[0] };
        ch.in_use = true;
        ch.context_handle = 0x11;
        let kept = unsafe { dxgk_ddi_reset_from_timeout(arg) };
        // DestroyContext could not release the channel and quarantined it
        // (issue 277): the slot stays, but it has no context, so the
        // withdrawn record is stale and the reset succeeds.
        let ch = unsafe { &mut (*ctx.hw_exec).channels[0] };
        ch.stuck = true;
        ch.stuck_context = 0x11;
        ch.context_handle = 0;
        let quarantined = unsafe { dxgk_ddi_reset_from_timeout(arg) };
        let slot = unsafe { (*ctx.hw_exec).channels[0].in_use };
        unsafe { ExFreePoolWithTag(ctx.hw_exec.cast(), NVWIN_POOL_TAG) };
        ctx.hw_exec = null_mut();
        assert_eq!(kept, NtStatus::UNSUCCESSFUL.raw());
        assert_eq!((quarantined, slot), (NtStatus::SUCCESS.raw(), true));
        assert_eq!(ctx.tracking[0].outstanding(), 0);
    })
}

#[test]
fn adapter_requires_a_matching_release_from_each_sibling() {
    with_adapter(|ctx| {
        ctx.adapter.lifecycle = nv_win_core::gpu::AdapterLifecycle::Started;
        ctx.access.bind();
        ctx.hw_exec = unsafe { HwExecManager::alloc_uninit() };
        assert!(!ctx.hw_exec.is_null());
        let mut value = 8u64;
        let ch = unsafe { &mut (*ctx.hw_exec).channels[0] };
        ch.in_use = true;
        ch.ready = true;
        ch.submitted_fence.store(10, Ordering::Release);
        ch.notified_fence.store(10, Ordering::Release);
        let sibling = &mut ch.siblings[1];
        sibling.ready = true;
        sibling
            .sem_cpu_va
            .store(from_mut(&mut value) as u64, Ordering::Release);
        sibling.submitted_fence.store(9, Ordering::Release);
        ctx.lanes[8].preemption.request(12);
        let arg = from_mut(ctx).cast();
        assert_eq!(
            unsafe { dxgk_ddi_reset_from_timeout(arg) },
            NtStatus::UNSUCCESSFUL.raw()
        );
        assert_eq!(value, 8);
        assert_eq!(ctx.lanes[8].preemption.pending(), Some(12));
        unsafe { core::ptr::write_volatile(&mut value, 9) };
        let result = unsafe { dxgk_ddi_reset_from_timeout(arg) };
        unsafe { ExFreePoolWithTag(ctx.hw_exec.cast(), NVWIN_POOL_TAG) };
        ctx.hw_exec = null_mut();
        assert_eq!((result, value), (0, 9));
        assert_eq!(ctx.lanes[8].preemption.acknowledged(), 12);
    })
}

#[test]
fn failed_hardware_recovery_pins_the_aborted_record() {
    with_adapter(|ctx| {
        ctx.adapter.lifecycle = nv_win_core::gpu::AdapterLifecycle::Started;
        ctx.access.bind();
        let mut trace = InterruptTrace::default();
        set_trace(ctx, &mut trace);
        let ticket = accept_submission(&ctx.lanes[0], &mut ctx.tracking[0], 1, 8, 11, true);
        {
            let r = ctx.tracking[0].record(ticket).unwrap();
            r.channel_flags = 4;
            r.context_mode = 1;
        }
        assert!(ctx.tracking[0].begin_issue(ticket, 12, 120));
        assert!(ctx.tracking[0].end_issue(ticket, false));
        let mut args = [0u32, 0, 0xffff];
        let status =
            unsafe { dxgk_ddi_reset_engine(from_mut(ctx).cast(), args.as_mut_ptr().cast()) };
        assert_eq!((status, args[2]), (NtStatus::UNSUCCESSFUL.raw(), 8));
        assert_eq!(ctx.tracking[0].retire(|_| true), None);
        assert!(ctx.tracking[0].unresolved_dma());
        assert_eq!(ctx.tracking[0].outstanding(), 1);
        assert!(trace.packets.is_empty());
    });
}

#[test]
fn publication_null_device_is_distinct_from_null_process() {
    let mut device: DxgkArgCreateDevice = unsafe { core::mem::zeroed() };
    let mut process: DxgkArgCreateProcess = unsafe { core::mem::zeroed() };
    device.h_device = 0x1234usize as Pvoid;
    process.h_kmd_process = 0x4567usize as Pvoid;
    assert_eq!(
        unsafe { dxgk_ddi_create_process(null_mut(), &mut process) },
        NtStatus::INVALID_PARAMETER.raw()
    );
    assert_eq!(process.h_kmd_process as usize, 0x4567);
    assert_eq!(
        unsafe { dxgk_ddi_create_device(null_mut(), &mut device) },
        NtStatus::NO_MEMORY.raw()
    );
    assert_eq!(device.h_device as usize, 0x1234);
}

#[test]
fn publication_unavailable_device_preserves_input_owner() {
    with_adapter(|ctx| {
        let mut device: DxgkArgCreateDevice = unsafe { core::mem::zeroed() };
        let mut owner = WddmProcessWrapper {
            adapter: ctx,
            handle: 0x874,
        };
        device.h_device = 0x1234usize as Pvoid;
        device.h_kmd_process = from_mut(&mut owner).cast();
        let original = device.h_kmd_process;
        let result = unsafe { dxgk_ddi_create_device(from_mut(ctx).cast(), &mut device) };
        assert_eq!(
            (result, device.h_device, device.h_kmd_process),
            (NtStatus::NO_MEMORY.raw(), null_mut(), original)
        );
    });
}

#[test]
fn publication_unavailable_process_clears_only_the_output() {
    with_adapter(|ctx| {
        let mut process: DxgkArgCreateProcess = unsafe { core::mem::zeroed() };
        process.h_dxgk_process = 0x1234usize as Pvoid;
        process.h_kmd_process = 0x4567usize as Pvoid;
        process.flags = 4;
        let adapter = from_mut(ctx).cast();
        let result = unsafe { dxgk_ddi_create_process(adapter, &mut process) };
        let actual = (
            result,
            process.h_dxgk_process as usize,
            process.h_kmd_process.is_null(),
            process.flags,
        );
        if result == 0 {
            unsafe { dxgk_ddi_destroy_process(adapter, process.h_kmd_process) };
        }
        assert_eq!(actual, (NtStatus::NO_MEMORY.raw(), 0x1234, true, 4));
    });
}

#[test]
fn publication_null_device_release() {
    assert_eq!(
        unsafe { dxgk_ddi_destroy_device(null_mut()) },
        NtStatus::SUCCESS.raw()
    );
}

#[test]
fn publication_allocation_rejects_before_batch_validation() {
    with_adapter(|ctx| {
        let mut a: DxgkArgCreateAllocation = unsafe { core::mem::zeroed() };
        a.h_resource = 0x6789usize as Pvoid;
        let status =
            unsafe { dxgk_ddi_create_allocation(from_mut(ctx).cast(), from_mut(&mut a).cast()) };
        assert_eq!(
            (status, a.h_resource),
            (NtStatus::NO_MEMORY.raw(), null_mut())
        );
    });
}

#[test]
fn publication_allocation_distinguishes_pool_and_adapter_failures() {
    with_adapter(|ctx| {
        ctx.access.bind();
        let mut private = private_allocation([1; 3]);
        let mut info = from_private(&mut private);
        let mut a: DxgkArgCreateAllocation = unsafe { core::mem::zeroed() };
        a.h_resource = 0x6789usize as Pvoid;
        a.num_allocations = 1;
        a.p_allocation_info = &mut info;
        crate::host::fail_next_allocation();
        let status =
            unsafe { dxgk_ddi_create_allocation(from_mut(ctx).cast(), from_mut(&mut a).cast()) };
        assert_eq!(
            (status, a.h_resource as usize),
            (NtStatus::NO_MEMORY.raw(), 0x6789)
        );
        ctx.access.unbind();
        let status =
            unsafe { dxgk_ddi_create_allocation(from_mut(ctx).cast(), from_mut(&mut a).cast()) };
        assert_eq!(
            (status, a.h_resource as usize),
            (NtStatus::NO_MEMORY.raw(), 0)
        );
    });
}

#[test]
fn publication_allocation_storage_survives_more_than_8192_live_allocations() {
    with_adapter(|ctx| {
        ctx.access.bind();
        let start = crate::host::pool_balance();
        let mut live = std::vec::Vec::new();
        for _ in 0..8193 {
            let mut private = private_allocation([1; 3]);
            let mut info = from_private(&mut private);
            unsafe { create_allocation_record(ctx, &mut info) }.unwrap();
            live.push(info.h_allocation);
        }
        assert_eq!(ctx.allocations.count, 8193);
        for flags in [0, 1] {
            for resource in [0, 0x6789usize] {
                let mut private = private_allocation([1; 3]);
                let mut info = from_private(&mut private);
                let mut a: DxgkArgCreateAllocation = unsafe { core::mem::zeroed() };
                a.h_resource = resource as Pvoid;
                a.num_allocations = 1;
                a.p_allocation_info = &mut info;
                a.flags = flags;
                let adapter = from_mut(ctx).cast();
                assert_eq!(
                    unsafe { dxgk_ddi_create_allocation(adapter, from_mut(&mut a).cast()) },
                    0
                );
                assert!(!info.h_allocation.is_null());
                let mut destroy: DxgkArgDestroyAllocation = unsafe { core::mem::zeroed() };
                destroy.num_allocations = 1;
                destroy.p_allocation_list = &info.h_allocation;
                destroy.h_resource = a.h_resource;
                assert_eq!(
                    unsafe { dxgk_ddi_destroy_allocation(adapter, from_mut(&mut destroy).cast()) },
                    0
                );
                assert_eq!(a.h_resource as usize, resource);
            }
        }
        for a in live.into_iter().rev() {
            unsafe { release_allocation_record(ctx, a) };
        }
        assert_eq!(ctx.allocations.count, 0);
        assert_eq!(crate::host::pool_balance(), start);
    });
}

#[test]
fn publication_null_allocation_teardown() {
    assert_eq!(
        unsafe { dxgk_ddi_destroy_allocation(null_mut(), null_mut()) },
        0
    );
}

#[derive(Default)]
struct RangeProbe {
    requests: std::vec::Vec<Reservation>,
    /// The processes that keep the driver's own addresses free, and the answer to that.
    windows: std::vec::Vec<u64>,
    window_status: i32,
    statuses: std::vec::Vec<i32>,
    nested_release: Option<(*mut WddmAdapterContext, Pvoid)>,
    released: Option<i32>,
}

unsafe extern "system" fn reserve_probe(device: Handle, request: *mut Reservation) -> i32 {
    let probe = unsafe { &mut *device.cast::<RangeProbe>() };
    let r = unsafe { &mut *request };
    if *r == Reservation::driver_window(r.process) {
        probe.windows.push(r.process);
        return probe.window_status;
    }
    let status = probe
        .statuses
        .get(probe.requests.len())
        .copied()
        .unwrap_or(0);
    probe.requests.push(*r);
    if let Some((adapter, h)) = probe.nested_release.take() {
        probe.released = Some(unsafe { dxgk_ddi_destroy_process(adapter.cast(), h) });
    }
    r.start = r.base + 0x2000_0000;
    r.flags |= 0x400;
    status
}

fn publication_fixture(ctx: &mut WddmAdapterContext, probe: &mut RangeProbe) -> Pvoid {
    ctx.access.bind();
    ctx.dxgk_interface.device_handle = from_mut(probe).cast();
    ctx.reserve_range = Some(reserve_probe);
    ctx.reservation_extra = 0x2000_0000;
    from_mut(ctx).cast()
}

fn create_owner(adapter: Pvoid, os: usize, flags: u32) -> Result<Pvoid, i32> {
    let mut arg: DxgkArgCreateProcess = unsafe { core::mem::zeroed() };
    arg.h_kmd_process = 0x321usize as Pvoid;
    arg.h_dxgk_process = os as Pvoid;
    arg.flags = flags;
    let result = unsafe { dxgk_ddi_create_process(adapter, &mut arg) };
    assert_eq!(arg.h_dxgk_process as usize, os);
    assert_eq!(arg.flags, flags);
    if result == 0 {
        assert!(!arg.h_kmd_process.is_null());
        Ok(arg.h_kmd_process)
    } else {
        assert!(arg.h_kmd_process.is_null());
        Err(result)
    }
}

fn create_owner_device(adapter: Pvoid, owner: Pvoid, flags: u32) -> Result<Pvoid, i32> {
    let mut arg: DxgkArgCreateDevice = unsafe { core::mem::zeroed() };
    arg.h_device = 0xb54usize as Pvoid;
    arg.h_kmd_process = owner;
    arg.flags = flags;
    let result = unsafe { dxgk_ddi_create_device(adapter, &mut arg) };
    if result == 0 {
        assert_eq!(arg.h_kmd_process, owner);
        assert!(!arg.h_device.is_null());
        Ok(arg.h_device)
    } else {
        assert!(arg.h_device.is_null() && arg.h_kmd_process.is_null());
        Err(result)
    }
}

#[test]
fn publication_interface_tail_needs_both_version_and_extent() {
    let mut v: DxgkInterfaceV2 = unsafe { core::mem::zeroed() };
    v.reserve = Some(reserve_probe);
    for (version, size, available) in [
        (0x5022, 0x120, false),
        (0x5023, 0x11f, false),
        (0x5023, 0x120, true),
        (0xb004, 0x170, true),
    ] {
        v.prefix.version = version;
        v.prefix.size = size;
        let result = unsafe { DxgkInterface::reserve_callback(from_mut(&mut v).cast()) };
        assert_eq!(result.is_some(), available);
    }
    let short = DxgkInterface::empty();
    assert!(unsafe { DxgkInterface::reserve_callback(&short) }.is_none());
}

#[test]
fn publication_reservations_and_failures_preserve_the_ddi_contract() {
    with_adapter(|ctx| {
        let mut probe = RangeProbe::default();
        let a = publication_fixture(ctx, &mut probe);
        assert_eq!(
            create_owner(a, 42, 4),
            Err(NtStatus::INVALID_PARAMETER.raw())
        );
        crate::host::fail_next_allocation();
        assert_eq!(create_owner(a, 42, 0), Err(NtStatus::NO_MEMORY.raw()));
        assert!(probe.requests.is_empty());
        probe.statuses = std::vec![1, 0];
        let p = create_owner(a, 42, 0).unwrap();
        assert_eq!(probe.requests.len(), 2);
        let r = &probe.requests;
        assert_eq!(
            (r[0].process, r[0].size, r[0].base, r[0].flags),
            (42, 0xe0000000, 0x20000000, 1)
        );
        assert_eq!(
            (r[1].process, r[1].size, r[1].base, r[1].flags),
            (42, 0x120000000, 0x100000000, 0x400)
        );
        assert!(r.iter().all(|x| x.alignment == 0x20000000 && x.start == 0));
        assert_eq!(probe.windows, [42]);
        let handle = ctx.wddm_state.process_owner(p as usize).unwrap();
        let ranges = ctx.wddm_state.process_ranges(handle).unwrap();
        assert_eq!(
            (ranges.user.start, ranges.private.start),
            (0x4000_0000, 0x1_2000_0000)
        );
        crate::host::fail_next_allocation();
        assert_eq!(create_owner_device(a, p, 1), Err(NtStatus::NO_MEMORY.raw()));
        assert_eq!(ctx.wddm_state.system_device(), None);
        assert_eq!(unsafe { dxgk_ddi_destroy_process(a, p) }, 0);
        assert_eq!(ctx.wddm_state.process_owner(p as usize), None);
        for statuses in [std::vec![-1], std::vec![0, -1], std::vec![0, 1]] {
            probe.requests.clear();
            probe.statuses = statuses;
            for _ in 0..70 {
                probe.requests.clear();
                assert_eq!(create_owner(a, 42, 0), Err(NtStatus::NO_MEMORY.raw()));
                assert_eq!(probe.requests.len(), probe.statuses.len());
            }
        }
        // Only a process that comes into being has that, and it can do without.
        assert_eq!(probe.windows, [42]);
        probe.statuses.clear();
        probe.window_status = NtStatus::INVALID_PARAMETER.raw();
        let p = create_owner(a, 43, 0).unwrap();
        assert_eq!(probe.windows, [42, 43]);
        assert_eq!(unsafe { dxgk_ddi_destroy_process(a, p) }, 0);
        ctx.reserve_range = None;
        assert_eq!(create_owner(a, 7, 0), Err(NtStatus::NO_MEMORY.raw()));
        let worker = create_owner(a, 7, 8).unwrap();
        assert_eq!(unsafe { dxgk_ddi_destroy_process(a, worker) }, 0);
        assert_eq!(
            unsafe { dxgk_ddi_destroy_process(a, 0x1234_deadcafeusize as Pvoid) },
            NtStatus::INVALID_PARAMETER.raw()
        );
    });
}

#[test]
fn publication_system_reuse_and_last_device_invalidation_are_independent() {
    with_adapter(|ctx| {
        let mut probe = RangeProbe::default();
        let a = publication_fixture(ctx, &mut probe);
        let p = create_owner(a, 10, 1).unwrap();
        let second = create_owner(a, 20, 1).unwrap();
        assert_eq!(p, second);
        assert_eq!(unsafe { dxgk_ddi_destroy_process(a, second) }, 0);
        let third = create_owner(a, 30, 1).unwrap();
        assert_eq!(third, p);
        assert_eq!(
            probe
                .requests
                .iter()
                .map(|r| r.process)
                .collect::<std::vec::Vec<_>>(),
            [10, 10, 20]
        );
        assert!(probe
            .requests
            .iter()
            .all(|r| (r.base, r.size, r.flags) == (0x20000000, 0x40000000, 0)));
        let d1 = create_owner_device(a, p, 1).unwrap();
        let d2 = create_owner_device(a, p, 0).unwrap();
        let id = unsafe { (*d1.cast::<WddmDeviceWrapper>()).handle };
        assert_eq!(ctx.wddm_state.system_device(), Some(id));
        assert_eq!(
            ctx.wddm_state.device_owner(id),
            ctx.wddm_state.process_owner(p as usize)
        );
        assert_eq!(unsafe { dxgk_ddi_destroy_device(d1) }, 0);
        assert_eq!(ctx.wddm_state.system_device(), None);
        let fourth = create_owner(a, 40, 1).unwrap();
        assert_eq!(fourth, p);
        assert_eq!(unsafe { dxgk_ddi_destroy_device(d2) }, 0);
        let other = create_owner(a, 50, 1).unwrap();
        assert_ne!(other, p);
        for token in [p, third, fourth] {
            assert_eq!(unsafe { dxgk_ddi_destroy_process(a, token) }, 0);
        }
        assert!(ctx.wddm_state.process_owner(p as usize).is_none());
        let also_other = create_owner(a, 60, 1).unwrap();
        assert_eq!(also_other, other);
        ctx.access.unbind();
        for token in [other, also_other] {
            assert_eq!(unsafe { dxgk_ddi_destroy_process(a, token) }, 0);
        }
    });
}

#[test]
fn publication_process_release_detaches_existing_devices_and_rejects_stale_tokens() {
    with_adapter(|ctx| {
        let mut probe = RangeProbe::default();
        let a = publication_fixture(ctx, &mut probe);
        let p = create_owner(a, 10, 1).unwrap();
        let d = create_owner_device(a, p, 1).unwrap();
        let id = unsafe { (*d.cast::<WddmDeviceWrapper>()).handle };
        assert_eq!(unsafe { dxgk_ddi_destroy_process(a, p) }, 0);
        assert_eq!(ctx.wddm_state.device_owner(id), None);
        assert_eq!(create_owner_device(a, p, 0), Err(NtStatus::NO_MEMORY.raw()));
        assert_eq!(unsafe { dxgk_ddi_destroy_device(d) }, 0);
        assert_eq!(
            unsafe { dxgk_ddi_destroy_process(a, p) },
            NtStatus::INVALID_PARAMETER.raw()
        );
    });
}

#[test]
fn publication_pending_reservation_keeps_cached_storage_alive_across_reentry() {
    with_adapter(|ctx| {
        let mut probe = RangeProbe::default();
        let a = publication_fixture(ctx, &mut probe);
        for outcome in [0, -1] {
            probe.requests.clear();
            probe.statuses = std::vec![0, outcome];
            let p = create_owner(a, 75, 1).unwrap();
            probe.nested_release = Some((a.cast(), p));
            let next = create_owner(a, 76, 1);
            assert_eq!(probe.released.take(), Some(0));
            if outcome == 0 {
                assert_eq!(next, Ok(p));
                assert_eq!(unsafe { dxgk_ddi_destroy_process(a, p) }, 0);
            } else {
                assert_eq!(next, Err(NtStatus::NO_MEMORY.raw()));
            }
            assert!(ctx.wddm_state.process_owner(p as usize).is_none());
        }
    });
}

#[test]
fn publication_recovery_latch_is_consumed_only_by_eligible_operations() {
    with_adapter(|ctx| {
        let a = from_mut(ctx).cast();
        let mut q: DxgkArgCreateDevice = unsafe { core::mem::zeroed() };
        for phase in 0..=4 {
            for reason in 0..=6 {
                ctx.access = Access::new(true, phase, reason, u32::MAX);
                assert_eq!(
                    unsafe { check_engine_reset(ctx, 0, 1) },
                    Err(NtStatus::NOT_SUPPORTED)
                );
                assert_eq!(ctx.access.latch(), u32::MAX);
                let blocked = phase != 0 && matches!(reason, 2 | 3);
                assert_eq!(
                    unsafe { check_engine_reset(ctx, 99, 0) },
                    Err(if blocked {
                        NtStatus::NOT_SUPPORTED
                    } else {
                        NtStatus::INVALID_PARAMETER
                    })
                );
                assert_eq!(ctx.access.latch(), if blocked { u32::MAX } else { 0 });
            }
            ctx.access = Access::new(true, phase, 0, 1);
            assert_eq!(
                unsafe { check_engine_reset(ctx, 0, 0) },
                Err(NtStatus::NOT_SUPPORTED)
            );
            let d = create_owner_device(a, null_mut(), 0).unwrap();
            assert_eq!(ctx.access.latch(), 1);
            assert_eq!(unsafe { dxgk_ddi_destroy_device(d) }, 0);
            ctx.access = Access::new(false, phase, 0, u32::MAX);
            assert_eq!(
                unsafe { dxgk_ddi_create_device(a, &mut q) },
                NtStatus::NO_MEMORY.raw()
            );
            assert_eq!(ctx.access.latch(), if phase == 0 { u32::MAX } else { 0 });
        }
    });
}

#[test]
fn publication_open_rejection_clears_only_the_first_output_before_validation() {
    with_adapter(|ctx| {
        let mut device = WddmDeviceWrapper {
            opens: allocation::Device::new(0),
            adapter: ctx,
            handle: ctx.wddm_state.create_device(0).unwrap(),
        };
        let mut args: DxgkArgOpenAllocation = unsafe { core::mem::zeroed() };
        let mut items: [DxgkOpenAllocationInfo; 2] = unsafe { core::mem::zeroed() };
        args.num_allocations = 2;
        args.p_open_allocation = items.as_mut_ptr();
        for access in [Access::default(), Access::new(true, 2, 0, 1)] {
            ctx.access = access;
            items[0].h_device_specific_allocation = 0xabcusize as Pvoid;
            items[1].h_device_specific_allocation = 0xdefusize as Pvoid;
            let status = unsafe {
                dxgk_ddi_open_allocation(from_mut(&mut device).cast(), from_mut(&mut args).cast())
            };
            assert_eq!(status, NtStatus::NO_MEMORY.raw());
            assert!(items[0].h_device_specific_allocation.is_null());
            assert_eq!(items[1].h_device_specific_allocation as usize, 0xdef);
        }
    });
}

#[test]
fn allocation_os_id_without_acquisition_is_never_a_device_handle() {
    with_adapter(|ctx| {
        ctx.access.bind();
        let mut device = WddmDeviceWrapper {
            opens: allocation::Device::new(0),
            adapter: ctx,
            handle: ctx.wddm_state.create_device(0).unwrap(),
        };
        let mut p = private_allocation([1; 3]);
        let mut item = DxgkOpenAllocationInfo {
            h_allocation: 0x1234,
            p_private_driver_data: p.as_mut_ptr().cast(),
            private_driver_data_size: 0x24a,
            h_device_specific_allocation: 0x4567usize as Pvoid,
            _pad0: 0,
            _pad1: 0,
        };
        let mut args: DxgkArgOpenAllocation = unsafe { core::mem::zeroed() };
        args.p_open_allocation = &mut item;
        args.num_allocations = 1;
        let st = unsafe {
            dxgk_ddi_open_allocation(from_mut(&mut device).cast(), from_mut(&mut args).cast())
        };
        assert_eq!(
            (st, item.h_device_specific_allocation as usize),
            (NtStatus::INVALID_PARAMETER.raw(), 0x4567)
        );
    });
}

#[test]
fn allocation_open_array_allocation_precedes_item_validation() {
    with_adapter(|ctx| {
        ctx.access.bind();
        let mut device = WddmDeviceWrapper {
            opens: allocation::Device::new(0),
            adapter: ctx,
            handle: ctx.wddm_state.create_device(0).unwrap(),
        };
        let mut item: DxgkOpenAllocationInfo = unsafe { core::mem::zeroed() };
        let mut args: DxgkArgOpenAllocation = unsafe { core::mem::zeroed() };
        args.p_open_allocation = &mut item;
        args.num_allocations = 1;
        crate::host::fail_next_allocation();
        let st = unsafe {
            dxgk_ddi_open_allocation(from_mut(&mut device).cast(), from_mut(&mut args).cast())
        };
        assert_eq!(st, NtStatus::NO_MEMORY.raw());
    });
}

#[test]
fn allocation_describe_null_outer_arguments_follow_the_wrapper_contract() {
    assert_eq!(
        unsafe { dxgk_ddi_describe_allocation(null_mut(), null_mut()) },
        0
    );
}

#[test]
fn allocation_open_inactive_zero_count_never_writes_past_the_list() {
    with_adapter(|ctx| {
        let mut device = WddmDeviceWrapper {
            opens: allocation::Device::new(0),
            adapter: ctx,
            handle: ctx.wddm_state.create_device(0).unwrap(),
        };
        let mut item: DxgkOpenAllocationInfo = unsafe { core::mem::zeroed() };
        item.h_device_specific_allocation = 0x123usize as Pvoid;
        let mut args: DxgkArgOpenAllocation = unsafe { core::mem::zeroed() };
        args.p_open_allocation = &mut item;
        let st = unsafe {
            dxgk_ddi_open_allocation(from_mut(&mut device).cast(), from_mut(&mut args).cast())
        };
        assert_eq!(st, NtStatus::NO_MEMORY.raw());
        // A non-null pointer with no WDK elements grants no writable storage.
        assert_eq!(item.h_device_specific_allocation as usize, 0x123);
    });
}

// Synthetic dxgkrnl service. Use different address spaces for the OS
// object ID, driver backing pointer, release cookie and per-device handle.
#[derive(Default)]
struct HandleTrace {
    value: Pvoid,
    reject: u32,
    retire_at: u32,
    adapter: *mut WddmAdapterContext,
    events: std::vec::Vec<(u32, usize, isize)>,
    malformed: bool,
}

std::thread_local! {
    static HANDLES:core::cell::RefCell<HandleTrace>=core::cell::RefCell::new(HandleTrace::default());
}
const COOKIE: usize = 0x101_00000000;
unsafe extern "system" fn acquire_probe(req: *const allocation::Request, out: *mut Pvoid) -> Pvoid {
    let req = unsafe { &*req };
    let id = req.id;
    crate::host::trace_event(5, id as usize);
    // Even a failed resolution may have touched the cookie output.
    unsafe {
        *out = (COOKIE | id as usize) as Pvoid;
    }
    let (ptr, retire) = HANDLES.with_borrow_mut(|t| {
        t.malformed |= req.kind != 1 || req.flags != 0 || SpinLock::current_irql() != 0;
        t.events.push((0, id as usize, crate::host::pool_balance()));
        (
            if id == t.reject { null_mut() } else { t.value },
            if id == t.retire_at {
                t.adapter
            } else {
                null_mut()
            },
        )
    });
    if !retire.is_null() {
        unsafe { release_allocation_record(retire, ptr) }
    }
    ptr
}
unsafe extern "system" fn release_probe(rel: allocation::Release) {
    crate::host::trace_event(6, rel.cookie as usize);
    HANDLES.with_borrow_mut(|t| {
        t.malformed |= rel.kind != 1 || SpinLock::current_irql() != 0;
        t.events
            .push((1, rel.cookie as usize, crate::host::pool_balance()));
    });
}
fn handle_probes() -> allocation::Callbacks {
    allocation::Callbacks {
        acquire: Some(acquire_probe),
        release: Some(release_probe),
    }
}
fn resolve_to(ctx: &mut WddmAdapterContext, value: Pvoid, reject: u32) {
    ctx.handles = handle_probes();
    HANDLES.with_borrow_mut(|t| {
        *t = HandleTrace {
            value,
            reject,
            adapter: ctx,
            ..Default::default()
        }
    });
}
fn expect_events(acq: usize, release: usize, base: isize, surviving: usize) {
    HANDLES.with_borrow(|t| {
        assert!(!t.malformed);
        assert_eq!(t.events.len(), acq + release);
        for (i, &event) in t.events[..acq].iter().enumerate() {
            // Array, current tracking node, and two records for
            // each previously successful opening.
            assert_eq!(event, (0, i + 1, base + 2 + 2 * i as isize));
        }
        for i in 0..release {
            // Scratch and any failed batch's published H are gone.
            // The tracking node itself is freed after each callback.
            assert_eq!(
                t.events[acq + i],
                (
                    1,
                    COOKIE | (i + 1),
                    base + (surviving + release - i) as isize
                )
            );
        }
    });
}
fn registered_surface(ctx: &mut WddmAdapterContext, p: &mut [u8; 0x24a]) -> Pvoid {
    let mut info = from_private(p);
    unsafe { create_allocation_record(ctx, &mut info) }.unwrap();
    info.h_allocation
}
fn open_items<const N: usize>(p: &mut [[u8; 0x24a]; N]) -> [DxgkOpenAllocationInfo; N] {
    core::array::from_fn(|i| DxgkOpenAllocationInfo {
        h_allocation: i as u32 + 1,
        _pad0: 0,
        p_private_driver_data: p[i].as_mut_ptr().cast(),
        private_driver_data_size: 0x24a,
        _pad1: 0,
        h_device_specific_allocation: (i + 1) as Pvoid,
    })
}
fn try_open(device: Pvoid, items: &mut [DxgkOpenAllocationInfo], mode: u32, flags: u32) -> i32 {
    let mut args: DxgkArgOpenAllocation = unsafe { core::mem::zeroed() };
    args.num_allocations = items.len() as u32;
    args.p_open_allocation = items.as_mut_ptr();
    args.flags = flags;
    args.subresource_index = mode;
    unsafe { dxgk_ddi_open_allocation(device, from_mut(&mut args).cast()) }
}
fn try_close(device: Pvoid, items: &[Pvoid]) {
    let mut args = allocation::Close {
        count: items.len() as u32,
        pad: 0,
        list: items.as_ptr(),
    };
    assert_eq!(
        unsafe { dxgk_ddi_close_allocation(device, from_mut(&mut args).cast()) },
        0
    );
}

#[test]
fn acquisition_requires_complete_versioned_callback_pair() {
    let mut ext: allocation::Interface = unsafe { core::mem::zeroed() };
    ext.handles = handle_probes();
    for (ver, size, expect) in [
        (0x500f, 0x130, false),
        (0x5010, 0x128, false),
        (0x5010, 0x12f, false),
        (0x5010, 0x130, true),
        (0xb004, 0x800, true),
    ] {
        ext.prefix.prefix.version = ver;
        ext.prefix.prefix.size = size;
        let cb = unsafe { allocation::Callbacks::load(&ext.prefix.prefix) };
        assert_eq!(
            (cb.acquire.is_some(), cb.release.is_some()),
            (expect, expect)
        );
    }
    with_adapter(|ctx| {
        ctx.access.bind();
        let d = create_owner_device(from_mut(ctx).cast(), null_mut(), 0).unwrap();
        resolve_to(ctx, 0x123usize as Pvoid, 0);
        ctx.handles.release = None;
        let mut p = [[0; 0x24a]];
        let mut items = open_items(&mut p);
        assert_eq!(
            try_open(d, &mut items, 0, 0),
            NtStatus::INVALID_PARAMETER.raw()
        );
        expect_events(0, 0, 1, 0);
        assert_eq!(unsafe { dxgk_ddi_destroy_device(d) }, 0);
        assert_eq!(crate::host::pool_balance(), 0);
    })
}

#[test]
fn allocation_same_id_multiple_openings_outlive_registration_and_close_once() {
    with_adapter(|ctx| {
        ctx.access.bind();
        let adapter = from_mut(ctx).cast();
        let d = create_owner_device(adapter, null_mut(), 0).unwrap();
        let d2 = create_owner_device(adapter, null_mut(), 2).unwrap();
        let a = registered_surface(ctx, &mut private_allocation([1; 3]));
        let b = a.cast::<allocation::Backing>();
        resolve_to(ctx, a, 0);
        let mut p = [[0; 0x24a]; 3];
        let mut items = open_items(&mut p);
        assert_eq!(try_open(d, &mut items[..2], 0, 0), 0);
        expect_events(2, 2, 3, 2);
        items[2].h_allocation = 1;
        resolve_to(ctx, a, 0);
        assert_eq!(try_open(d2, &mut items[2..], 0, 0), 0);
        expect_events(1, 1, 5, 1);
        let h = items.each_ref().map(|i| i.h_device_specific_allocation);
        assert!(h[2] != h[0] && h[0] != h[1]);
        for (i, v) in h.iter().enumerate() {
            let opening = unsafe { &*v.cast::<allocation::Opening>() };
            assert_eq!(
                (opening.backing, opening.id, opening.flags),
                (b, [1, 2, 1][i], 0x3ffc)
            );
        }
        assert_eq!(unsafe { ((*b).refs.count(), (*b).count) }, (5, 3));
        try_close(d2, &[h[0], null_mut()]);
        assert_eq!(unsafe { (*b).refs.count() }, 5);
        try_close(d, &[h[1], h[1]]);
        assert_eq!(unsafe { (*b).refs.count() }, 4);
        unsafe {
            release_allocation_record(ctx, a);
            release_allocation_record(ctx, a);
        }
        assert_eq!(ctx.allocations.count, 0);
        assert_eq!(unsafe { ((*b).refs.count(), (*b).count) }, (2, 2));
        assert_eq!(
            unsafe { (*h[0].cast::<allocation::Opening>()).flags },
            0xbffc
        );
        // A retired pointer is no longer eligible for a new Open.
        resolve_to(ctx, a, 0);
        assert_eq!(
            try_open(d, &mut items[..1], 0, 0),
            NtStatus::INVALID_PARAMETER.raw()
        );
        expect_events(1, 1, 5, 0);
        ctx.access.unbind();
        let list = [null_mut(), h[0]];
        try_close(d, &list);
        assert_eq!(list, [null_mut(), h[0]]);
        assert_eq!(unsafe { (*b).refs.count() }, 1);
        assert_eq!(unsafe { dxgk_ddi_destroy_device(d2) }, 0);
        assert_eq!(crate::host::pool_balance(), 1);
        assert_eq!(unsafe { dxgk_ddi_destroy_device(d) }, 0);
        assert_eq!(crate::host::pool_balance(), 0);
    });
}

#[test]
fn allocation_open_failure_order_and_rollback_are_per_entry() {
    with_adapter(|ctx| {
        ctx.access.bind();
        let d = create_owner_device(from_mut(ctx).cast(), null_mut(), 0).unwrap();
        let a = registered_surface(ctx, &mut private_allocation([1; 3]));
        let b = a.cast::<allocation::Backing>();
        let base = crate::host::pool_balance();
        let invalid = NtStatus::INVALID_PARAMETER.raw();
        let oom = NtStatus::NO_MEMORY.raw();
        // (failed allocation attempt, bad OS ID, bad private record, status,
        //  acquire calls, release calls, published then withdrawn)
        for (fail, id, short, status, acquires, releases, cleared) in [
            (1, 0, 0, oom, 0, 0, 0),
            (2, 0, 0, invalid, 0, 0, 0),
            (3, 0, 0, oom, 1, 1, 0),
            (4, 0, 0, invalid, 1, 1, 1),
            (5, 0, 0, oom, 2, 2, 1),
            (6, 0, 0, invalid, 2, 2, 2),
            (7, 0, 0, oom, 3, 3, 2),
            (0, 1, 0, invalid, 1, 0, 0),
            (0, 2, 0, invalid, 2, 1, 1),
            (0, 3, 0, invalid, 3, 2, 2),
            (0, 0, 3, invalid, 3, 3, 2),
            (0, 0, 2, invalid, 2, 2, 1),
        ] {
            let mut p = [[0; 0x24a]; 3];
            let mut items = open_items(&mut p);
            if short != 0 {
                items[short - 1].private_driver_data_size -= 1;
            }
            resolve_to(ctx, a, id);
            crate::host::fail_allocation(fail);
            assert_eq!(try_open(d, &mut items, 0, 0), status);
            expect_events(acquires, releases, base, 0);
            for (i, item) in items.iter().enumerate() {
                assert_eq!(
                    item.h_device_specific_allocation as usize,
                    if i < cleared { 0 } else { i + 1 }
                );
            }
            assert_eq!(unsafe { ((*b).refs.count(), (*b).count) }, (2, 0));
            assert_eq!(crate::host::pool_balance(), base);
        }
        unsafe { allocation::drain(ctx) };
        assert_eq!((ctx.allocations.count, crate::host::pool_balance()), (0, 0));
    })
}

#[test]
fn allocation_registry_checks_resolved_identity_after_reentrant_destruction() {
    with_adapter(|ctx| {
        ctx.access.bind();
        let d = create_owner_device(from_mut(ctx).cast(), null_mut(), 0).unwrap();
        let a = registered_surface(ctx, &mut private_allocation([1; 3]));
        let mut p = [[0; 0x24a]; 2];
        let mut items = open_items(&mut p);
        resolve_to(ctx, usize::MAX as Pvoid, 0);
        assert_eq!(
            try_open(d, &mut items, 0, 0),
            NtStatus::INVALID_PARAMETER.raw()
        );
        expect_events(1, 1, 2, 0);
        // Reenter DestroyAllocation at the second callback while the
        // first H is live. It must unpublish A without freeing H's A.
        resolve_to(ctx, a, 0);
        HANDLES.with_borrow_mut(|t| t.retire_at = 2);
        assert_eq!(
            try_open(d, &mut items, 0, 0),
            NtStatus::INVALID_PARAMETER.raw()
        );
        assert!(items[0].h_device_specific_allocation.is_null());
        assert_eq!(items[1].h_device_specific_allocation as usize, 2);
        HANDLES.with_borrow(|t| {
            assert!(!t.malformed);
            assert_eq!(
                &t.events,
                &[(0, 1, 4), (0, 2, 6), (1, COOKIE | 1, 3), (1, COOKIE | 2, 2)]
            );
        });
        assert_eq!((ctx.allocations.count, crate::host::pool_balance()), (0, 1));
        assert_eq!(unsafe { dxgk_ddi_destroy_device(d) }, 0);
        assert_eq!(crate::host::pool_balance(), 0);
    })
}

#[test]
fn allocation_reconstruction_uses_original_width_and_validates_before_mutation() {
    with_adapter(|ctx| {
        ctx.access.bind();
        let d = create_owner_device(from_mut(ctx).cast(), null_mut(), 2).unwrap();
        let mut source = private_allocation([1; 3]);
        source[0x16] = 8;
        source[0x120] = 2;
        source[0x30..0x34].copy_from_slice(&1920u32.to_le_bytes());
        source[0x112..0x116].copy_from_slice(&12345u32.to_le_bytes());
        let a = registered_surface(ctx, &mut source);
        let mut p = [[0x57u8; 0x24a]];
        p[0][0x21] |= 0x80;
        p[0][0x16] |= 0x84;
        let mut items = open_items(&mut p);
        resolve_to(ctx, a, 0);
        for mode in [1, 2, u32::MAX] {
            let before = p;
            assert_eq!(
                try_open(d, &mut items, mode, 1),
                NtStatus::INVALID_PARAMETER.raw()
            );
            assert_eq!(p, before);
        }
        p[0][0x21] &= 0x7f;
        let before = p;
        assert_eq!(try_open(d, &mut items, 1, 0), 0);
        assert_eq!(p, before);
        try_close(d, &[items[0].h_device_specific_allocation]);
        assert_eq!(try_open(d, &mut items, 1, 1), 0);
        let h = items[0]
            .h_device_specific_allocation
            .cast::<allocation::Opening>();
        assert_eq!(unsafe { (*h).flags }, 0x3ffd);
        assert_eq!(&p[0][..0x10], &before[0][..0x10]);
        assert_eq!(allocation_word(&p[0], 0x30), 1920);
        assert_eq!(allocation_word(&p[0], 0x112), 0x57575757);
        assert_eq!(allocation_word(&p[0], 0x116), 12345);
        assert_eq!(allocation_word(&p[0], 0x11a), 0);
        assert_eq!(p[0][0x16], 8);
        assert_eq!(&p[0][0x222..], &before[0][0x222..]);
        // Leave H and A open to test adapter-level cleanup.
        unsafe { allocation::drain(ctx) };
        assert_eq!(crate::host::pool_balance(), 0);
    })
}

#[test]
fn describe_allocation_updates_exactly_seven_words_and_uses_owned_surface() {
    with_adapter(|ctx| {
        ctx.access.bind();
        for (usage, selector, alternate, flags, expected, height, den) in [
            (5u32, 0x2au32, 0u32, 0u64, 21u32, 1080u32, u32::MAX),
            (0x8015, 0x36, 0, 1 << 26, 21, 123, 0),
            (0, 0x25, 40, 1 << 52, 40, 123, 0),
            (0, 0, 129, 0, 129, 1080, 0),
            (0, 0x800, 21, 0, 0, 1080, 0),
        ] {
            let mut p = private_allocation([1; 3]);
            p[0x10..0x18].copy_from_slice(&flags.to_le_bytes());
            for (o, v) in [
                (0x20, usage),
                (0x28, selector),
                (0x2c, alternate),
                (0x30, 0),
                (0x34, 1080),
                (0x50, 60000),
                (0x54, 0),
                (0x58, 35),
                (0x5c, 16),
                (0x6a, 123),
            ] {
                p[o..o + 4].copy_from_slice(&v.to_le_bytes());
            }
            let a = registered_surface(ctx, &mut p);
            p.fill(0xcc);
            let adapter = from_mut(ctx).cast();
            let mut q = DxgkArgDescribeAllocation {
                h_allocation: a,
                width: 1,
                height: 2,
                format: 3,
                multisample_method: [4, 5],
                refresh_rate: [6, 7],
                private_driver_format_attribute: 8,
                flags: 9,
                rotation: 10,
            };
            assert_eq!(
                unsafe { dxgk_ddi_describe_allocation(adapter, from_mut(&mut q).cast()) },
                0
            );
            assert_eq!((q.width, q.height, q.format), (0, height, expected));
            if usage == 0x8015 {
                for (adapter_version, provider_version, format) in
                    [(0x2600, 0x2106, 31), (0x2106, 0x2200, 21)]
                {
                    ctx.model =
                        driver_settings::DeviceModel::existing(adapter_version, provider_version);
                    let adapter = from_mut(ctx).cast();
                    assert_eq!(
                        unsafe { dxgk_ddi_describe_allocation(adapter, from_mut(&mut q).cast()) },
                        0
                    );
                    assert_eq!(q.format, format);
                }
                ctx.model = driver_settings::DeviceModel::existing(0x2600, 0x2600);
            }
            assert_eq!(
                (q.multisample_method, q.refresh_rate),
                ([3, 0], [60000, den])
            );
            assert_eq!(
                (
                    q.h_allocation,
                    q.private_driver_format_attribute,
                    q.flags,
                    q.rotation
                ),
                (a, 8, 9, 10)
            );
            unsafe { release_allocation_record(ctx, a) };
            for bad in [null_mut(), a, usize::MAX as Pvoid] {
                q.h_allocation = bad;
                q.width = 55;
                q.height = 7;
                q.format = 0;
                assert_eq!(
                    unsafe { dxgk_ddi_describe_allocation(adapter, from_mut(&mut q).cast()) },
                    0
                );
                assert_eq!((q.width, q.height, q.format), (55, 7, 0));
            }
        }
        assert_eq!(crate::host::pool_balance(), 0);
    })
}

#[test]
fn allocation_link_lock_order_and_callback_boundaries() {
    with_adapter(|ctx| {
        ctx.access.bind();
        let d = create_owner_device(from_mut(ctx).cast(), null_mut(), 0).unwrap();
        let a = registered_surface(ctx, &mut private_allocation([1; 3]));
        resolve_to(ctx, a, 0);
        let mut p = [[0; 0x24a]];
        let mut items = open_items(&mut p);
        crate::host::trace_begin();
        assert_eq!(try_open(d, &mut items, 0, 0), 0);
        let t = crate::host::trace_end();
        assert_eq!(t.len(), 8, "{t:x?}");
        let (backing, device, queue) = (t[1].1, t[2].1, t[3].1);
        assert!(backing != device && queue != device && queue != backing);
        assert_eq!(
            t,
            [
                (5, 1, 0),
                (1, backing, 0),
                (1, device, 0),
                (3, queue, 2),
                (4, queue, 2),
                (2, device, 0),
                (2, backing, 0),
                (6, COOKIE | 1, 0)
            ]
        );
        crate::host::trace_begin();
        try_close(d, &[items[0].h_device_specific_allocation]);
        let t = crate::host::trace_end();
        assert!(
            t.ends_with(&[
                (1, backing, 0),
                (2, backing, 0),
                (1, device, 0),
                (3, queue, 2),
                (4, queue, 2),
                (2, device, 0)
            ]),
            "{t:x?}"
        );
        assert_eq!(SpinLock::current_irql(), 0);
        unsafe { allocation::drain(ctx) };
        assert_eq!(crate::host::pool_balance(), 0);
    })
}

#[test]
fn allocation_concurrent_opens_keep_unregistered_storage_until_last_close() {
    use std::sync::mpsc;
    use std::time::Duration;
    const WORKERS: usize = 8;
    const WAIT: Duration = Duration::from_secs(10);
    with_adapter(|ctx| {
        ctx.access.bind();
        let adapter = from_mut(ctx).cast();
        let devices = [
            create_owner_device(adapter, null_mut(), 0).unwrap() as usize,
            create_owner_device(adapter, null_mut(), 0).unwrap() as usize,
        ];
        let a = registered_surface(ctx, &mut private_allocation([1; 3])) as usize;
        resolve_to(ctx, a as Pvoid, 0);
        // Share only the opaque handles. All participants have their
        // own caller buffers and dxgkrnl mock, never a Rust &mut ctx.
        let workers_balance = std::thread::scope(|scope| {
            let (ready_tx, ready_rx) = mpsc::channel();
            let mut go = std::vec::Vec::new();
            let mut workers = std::vec::Vec::new();
            for i in 0..WORKERS {
                let (tx, rx) = mpsc::channel();
                go.push(tx);
                let ready = ready_tx.clone();
                let device = devices[i % 2];
                workers.push(scope.spawn(move || {
                    let d = device as Pvoid;
                    HANDLES.with_borrow_mut(|t| t.value = a as Pvoid);
                    let mut p = [[0; 0x24a]; 2];
                    let mut items = open_items(&mut p);
                    for _ in 0..128 {
                        assert_eq!(try_open(d, &mut items, 0, 1), 0);
                        try_close(
                            d,
                            &[
                                items[1].h_device_specific_allocation,
                                items[0].h_device_specific_allocation,
                            ],
                        );
                    }
                    assert_eq!(try_open(d, &mut items, 0, 0), 0);
                    ready.send(()).unwrap();
                    rx.recv_timeout(WAIT).unwrap();
                    try_close(
                        d,
                        &[
                            items[0].h_device_specific_allocation,
                            items[1].h_device_specific_allocation,
                        ],
                    );
                    HANDLES.with_borrow(|t| assert!(!t.malformed));
                    crate::host::pool_balance()
                }));
            }
            drop(ready_tx);
            for _ in 0..WORKERS {
                ready_rx.recv_timeout(WAIT).unwrap();
            }
            let b = a as *mut allocation::Backing;
            assert_eq!(unsafe { (*b).count }, 2 * WORKERS);
            unsafe { release_allocation_record(ctx, a as Pvoid) };
            assert_eq!(unsafe { (*b).refs.count() as usize }, 2 * WORKERS);
            for tx in go {
                tx.send(()).unwrap();
            }
            workers
                .into_iter()
                .map(|w| w.join().unwrap())
                .sum::<isize>()
        });
        for d in devices {
            assert_eq!(unsafe { dxgk_ddi_destroy_device(d as Pvoid) }, 0);
        }
        assert_eq!(ctx.allocations.count, 0);
        assert_eq!(workers_balance + crate::host::pool_balance(), 0);
    })
}

#[test]
fn early_model_query_caches_the_actual_request_and_driver_caps_use_that_choice() {
    with_adapter(|ctx| {
        driver_settings::with_model(0x3200, || {
            ctx.platform.os = crate::dma::policy::Windows {
                major: 10,
                minor: 0,
                build: 26300,
            };
            ctx.physical_device_object = core::ptr::dangling_mut();
            for (v, expected) in [
                (None, 0x2000),
                (Some(0u32), 0x1000),
                (Some(0x6011), 0x2106),
                (Some(0x11007), 0x2600),
            ] {
                ctx.model = driver_settings::DeviceModel::default();
                let mut input = [0xafu8; 6];
                input[1..5].copy_from_slice(&v.unwrap_or_default().to_le_bytes());
                let mut output = [0xccu8; 6];
                let mut q = DxgkArgQueryAdapterInfo {
                    r#type: 29,
                    _pad0: 0,
                    input_data: if v.is_none() {
                        null_mut()
                    } else {
                        input[1..].as_mut_ptr().cast()
                    },
                    input_data_size: 4,
                    _pad1: 0,
                    output_data: output[1..].as_mut_ptr().cast(),
                    output_data_size: 3,
                    flags: 0,
                    h_kmd_process_handle: null_mut(),
                };
                let mut query = |q: &mut DxgkArgQueryAdapterInfo| unsafe {
                    dxgk_ddi_query_adapter_info(from_mut(ctx).cast(), q)
                };
                assert_eq!(query(&mut q), NtStatus::INVALID_PARAMETER.raw());
                assert_eq!(output, [0xcc; 6]);
                q.output_data_size = 4;
                if v.is_some() {
                    q.input_data_size = 3;
                    assert_eq!(query(&mut q), NtStatus::INVALID_PARAMETER.raw());
                    q.input_data_size = 4;
                }
                assert_eq!(query(&mut q), 0);
                assert_eq!(allocation_word(&output, 1), expected);
                input[1..5].copy_from_slice(&0x9006u32.to_le_bytes());
                q.input_data = input[1..].as_mut_ptr().cast();
                output[1..5].fill(0);
                assert_eq!(query(&mut q), 0);
                assert_eq!(allocation_word(&output, 1), expected);
                assert_eq!((output[0], output[5]), (0xcc, 0xcc));
                let mut caps = [0u8; 0x200];
                q.r#type = 1;
                q.output_data = caps.as_mut_ptr().cast();
                q.output_data_size = caps.len() as u32;
                assert_eq!(query(&mut q), 0);
                assert_eq!(allocation_word(&caps, 0x150), expected);
                assert_eq!(ctx.model.adapter(), expected);
                assert_eq!(
                    ctx.model.provider(),
                    if expected == 0x1000 { 0 } else { expected }
                );
            }
        });
    });
}

#[test]
fn device_info_preserves_callback_status_and_unwinds_startup_resources() {
    struct Info {
        status: i32,
        list: [u32; 10],
        name: [u16; 2],
    }
    unsafe extern "system" fn provide(handle: Handle, out: *mut DxgkDeviceInfo) -> i32 {
        let data = unsafe { &mut *handle.cast::<Info>() };
        let info = unsafe { &mut *out };
        info.device_registry_path = UnicodeString {
            length: 2,
            maximum_length: 4,
            buffer: data.name.as_mut_ptr(),
        };
        info.translated_resource_list = data.list.as_ptr().cast();
        info.system_memory_size = 0x10_0000_0000;
        data.status
    }
    with_adapter(|ctx| {
        let mut input = Info {
            status: NtStatus::INVALID_PARAMETER.raw(),
            list: [1, 5, 7, 1, 1, 3, 0x10000, 0, 0x1000, 0],
            name: [65, 0],
        };
        ctx.dxgk_interface.device_handle = from_mut(&mut input).cast();
        ctx.dxgk_interface.dxgk_cb_get_device_information = Some(provide);
        let os = ctx.dxgk_interface;
        let scope = gm200_rom::StartScope::new(&os);
        let (status, receipt) = unsafe { capture_device_info(ctx, &scope) };
        assert_eq!(status, input.status);
        assert!(receipt.is_none());
        assert_eq!(crate::host::pool_balance(), 0);
        input.status = 0x4000_0001;
        let (status, receipt) = unsafe { capture_device_info(ctx, &scope) };
        assert_eq!(status, input.status);
        assert!(receipt.is_none());
        input.list.fill(0);
        input.name.fill(0);
        assert_eq!(ctx.rm_server.system_memory_bytes, 0x10_0000_0000);
        unsafe { ctx.resources.decode() }.unwrap();
        let bar = ctx.resources.memory(0);
        assert_eq!((bar.physical_address, bar.size), (0x10000, 0x1000));
        assert!(unsafe { ctx.bar0_map.map_ranges(bar, Default::default(), 0) });
        assert_eq!(crate::host::pool_balance(), 3);
        unsafe {
            release_device_info(ctx);
            release_device_info(ctx)
        };
        assert_eq!(crate::host::pool_balance(), 0);
        assert!(!ctx.resources.active());
    });
}

/// Only synthetic directory metadata; no authentic ROM or firmware.
fn gm200_metadata_fixture() -> [u8; 2048] {
    let mut rom = [0u8; 2048];
    rom[..2].copy_from_slice(&[0x55, 0xaa]);
    rom[0x18..0x1a].copy_from_slice(&0x40u16.to_le_bytes());
    rom[0x40..0x44].copy_from_slice(b"PCIR");
    rom[0x44..0x46].copy_from_slice(&0x10deu16.to_le_bytes());
    rom[0x46..0x48].copy_from_slice(&0x17fdu16.to_le_bytes());
    rom[0x4a..0x4c].copy_from_slice(&0x18u16.to_le_bytes());
    rom[0x50..0x52].copy_from_slice(&4u16.to_le_bytes());
    rom[0x55] = 0x80;
    rom[0x100..0x10c].copy_from_slice(&[0xff, 0xb8, b'B', b'I', b'T', 0, 0, 1, 12, 6, 2, 0]);
    rom[0x10b] = 0u8.wrapping_sub(
        rom[0x100..0x10c]
            .iter()
            .fold(0u8, |a, b| a.wrapping_add(*b)),
    );
    rom[0x10c..0x118].copy_from_slice(&[b'I', 1, 28, 0, 0x80, 1, b'p', 2, 4, 0, 0xc0, 1]);
    for (n, val) in [0x200u16, 16, 0x240, 16].iter().enumerate() {
        let at = 0x180 + 20 + n * 2;
        rom[at..at + 2].copy_from_slice(&val.to_le_bytes());
    }
    rom[0x1c0..0x1c4].copy_from_slice(&0x400u32.to_le_bytes());
    rom
}

struct Gm200Mock {
    status: NtStatusRaw,
    context: Pvoid,
    pdo: *mut DeviceObject,
    list: [u32; 10],
    name: [u16; 2],
    rom: [u8; 2048],
    calls: usize,
    mode: u8,
    bad_request: bool,
    map_calls: usize,
    unmap_calls: usize,
    map_status: NtStatusRaw,
    unmap_status: NtStatusRaw,
    map_mode: u8,
    mapped: [u32; 1024],
}

unsafe extern "system" fn gm200_get_info(handle: Handle, out: *mut DxgkDeviceInfo) -> NtStatusRaw {
    let m = unsafe { &mut *handle.cast::<Gm200Mock>() };
    let info = unsafe { &mut *out };
    info.miniport_device_context = m.context;
    info.physical_device_object = m.pdo;
    info.translated_resource_list = m.list.as_ptr().cast();
    info.device_registry_path = UnicodeString {
        length: 2,
        maximum_length: 4,
        buffer: m.name.as_mut_ptr(),
    };
    m.status
}

unsafe extern "system" fn gm200_read_mock(
    handle: Handle,
    space: u32,
    out: Pvoid,
    offset: u32,
    len: u32,
    read: *mut u32,
) -> NtStatusRaw {
    let m = unsafe { &mut *handle.cast::<Gm200Mock>() };
    m.calls += 1;
    let end = offset as usize + len as usize;
    if space != 0x5269_6350 || len == 0 || end > m.rom.len() || read.is_null() || out.is_null() {
        m.bad_request = true;
        return NtStatus::INVALID_PARAMETER.raw();
    }
    unsafe {
        core::ptr::copy_nonoverlapping(
            m.rom.as_ptr().add(offset as usize),
            out.cast::<u8>(),
            len as usize,
        );
        *read = match m.mode {
            1 => len - 1,
            2 => len + 1,
            _ => len,
        };
    }
    match m.mode {
        3 => NtStatus::UNSUCCESSFUL.raw(),
        4 => 0x4000_0001,
        _ => NtStatus::SUCCESS.raw(),
    }
}

unsafe extern "system" fn gm200_map_mock(
    handle: Handle,
    physical: crate::pci::WdkPhysicalAddress,
    length: u32,
    io: u8,
    user: u8,
    caching: i32,
    address: *mut Pvoid,
) -> NtStatusRaw {
    let m = unsafe { &mut *handle.cast::<Gm200Mock>() };
    m.map_calls += 1;
    if unsafe { physical.quad_part } != 0x10000
        || length != 0x1000
        || io != 0
        || user != 0
        || caching != 0
        || address.is_null()
    {
        m.bad_request = true;
        return NtStatus::INVALID_PARAMETER.raw();
    }
    if !unsafe { *address }.is_null() {
        m.bad_request = true;
        return NtStatus::INVALID_PARAMETER.raw();
    }
    unsafe {
        *address = match m.map_mode {
            1 => null_mut(),
            2 => m.mapped.as_mut_ptr().cast::<u8>().add(1).cast(),
            _ => m.mapped.as_mut_ptr().cast(),
        };
    }
    m.map_status
}

unsafe extern "system" fn gm200_unmap_mock(handle: Handle, address: Pvoid) -> NtStatusRaw {
    let m = unsafe { &mut *handle.cast::<Gm200Mock>() };
    m.unmap_calls += 1;
    let expected: Pvoid = match m.map_mode {
        2 => unsafe { m.mapped.as_mut_ptr().cast::<u8>().add(1).cast() },
        _ => m.mapped.as_mut_ptr().cast(),
    };
    if address != expected {
        m.bad_request = true;
        return NtStatus::INVALID_PARAMETER.raw();
    }
    m.unmap_status
}

unsafe extern "system" fn gm200_other_unmap(_handle: Handle, _address: Pvoid) -> NtStatusRaw {
    NtStatus::NOT_SUPPORTED.raw()
}

fn gm200_identity() -> nv_win_core::gpu::ProbedIdentity {
    use nv_win_core::gpu::{chip_arch::BootId, gsp_boot::DEFAULT_GSP_ABI};
    nv_win_core::gpu::ProbedIdentity {
        boot0: 0x1200_00a1,
        boot42: 0x1201_0000,
        boot_id: BootId::decode(0x1200_00a1, 0x1201_0000),
        arch_family: ArchFamily::Maxwell2,
        gsp_abi: DEFAULT_GSP_ABI,
        gsp_firmware: None,
        pci_device_id: 0x17fd,
        pci_subsys_id: 0,
    }
}

fn gm200_fixture(ctx: &mut WddmAdapterContext, mock: &mut Gm200Mock, pdo: *mut DeviceObject) {
    ctx.physical_device_object = pdo;
    mock.context = from_mut(ctx).cast();
    mock.pdo = pdo;
    ctx.pci_snapshot.config[..4].copy_from_slice(&[0xde, 0x10, 0xfd, 0x17]);
    ctx.dxgk_interface.size = size_of::<DxgkInterface>() as u32;
    ctx.dxgk_interface.version = DXGKDDI_INTERFACE_VERSION_WDDM2_0;
    ctx.dxgk_interface.device_handle = from_mut(mock).cast();
    ctx.dxgk_interface.dxgk_cb_get_device_information = Some(gm200_get_info);
    ctx.dxgk_interface.dxgk_cb_read_device_space = Some(gm200_read_mock);
    ctx.dxgk_interface.dxgk_cb_map_memory = Some(gm200_map_mock);
    ctx.dxgk_interface.dxgk_cb_unmap_memory = Some(gm200_unmap_mock);
}

fn gm200_mock() -> Gm200Mock {
    Gm200Mock {
        status: 0,
        context: null_mut(),
        pdo: null_mut(),
        list: [1, 5, 7, 1, 1, 3, 0x10000, 0, 0x1000, 0],
        name: [65, 0],
        rom: gm200_metadata_fixture(),
        calls: 0,
        mode: 0,
        bad_request: false,
        map_calls: 0,
        unmap_calls: 0,
        map_status: 0,
        unmap_status: 0,
        map_mode: 0,
        mapped: [0x1234_5678; 1024],
    }
}

#[test]
fn gm200_wdk_bar_pair_uses_only_translated_bar0_and_preserves_refusal() {
    // Type-check the exact x64 WDK declarations and callback fields.
    let _: crate::pci::MapMemory = gm200_map_mock;
    let _: crate::pci::UnmapMemory = gm200_unmap_mock;
    with_adapter(|ctx| {
        let mut pdo_cookie = 0u8;
        let mut mock = gm200_mock();
        gm200_fixture(ctx, &mut mock, from_mut(&mut pdo_cookie).cast());
        let os = ctx.dxgk_interface;
        let scope = gm200_rom::StartScope::new(&os);
        let (status, owner) = unsafe { capture_device_info(ctx, &scope) };
        assert_eq!(status, 0);
        // The original callback's storage may disappear after capture.
        mock.list.fill(0);
        unsafe { ctx.resources.decode() }.unwrap();
        let balance = crate::host::pool_balance();
        assert_eq!(unsafe { map_start_bar0(ctx, owner.as_ref(), 0) }, 0);
        assert_eq!(crate::host::pool_balance(), balance);
        assert_eq!((mock.map_calls, mock.unmap_calls), (1, 0));
        assert!(ctx.bar0_map.wdk_owned());
        assert_eq!(ctx.bar0_map.read32(0), 0x1234_5678);
        assert!(!mock.bad_request);
        assert_eq!(
            unsafe {
                gm200_rom::refused_status(ctx, owner, &gm200_identity(), 0, NtStatus::NOT_SUPPORTED)
            },
            NtStatus::NOT_SUPPORTED.raw()
        );
        let mut sources = 0x1234;
        let mut children = 0x5678;
        assert_eq!(
            unsafe {
                finish_start(
                    from_mut(ctx),
                    NtStatus::NOT_SUPPORTED.raw(),
                    &mut sources,
                    &mut children,
                )
            },
            NtStatus::NOT_SUPPORTED.raw()
        );
        assert_eq!((sources, children), (0x1234, 0x5678));
        assert_eq!((mock.map_calls, mock.unmap_calls), (1, 1));
        assert!(!ctx.bar0_map.wdk_owned());
        assert!(!ctx.resources.active());
        assert_eq!(ctx.bar0_map.read32(0), u32::MAX);
        assert_eq!(unsafe { release_device_info(ctx) }, 0);
        assert_eq!(mock.unmap_calls, 1);
        assert_eq!(crate::host::pool_balance(), 0);
    });
}

#[test]
fn gm200_wdk_map_rejects_invalid_results_and_pairs_successful_malformed_address() {
    with_adapter(|ctx| {
        let mut pdo_cookie = 0u8;
        for (status, mode, expected, paired) in [
            (
                NtStatus::INSUFFICIENT_RESOURCES.raw(),
                0,
                NtStatus::INSUFFICIENT_RESOURCES.raw(),
                false,
            ),
            (0x4000_0001, 0, NtStatus::UNSUCCESSFUL.raw(), false),
            (0, 1, NtStatus::UNSUCCESSFUL.raw(), false),
            (0, 2, NtStatus::UNSUCCESSFUL.raw(), true),
        ] {
            let mut mock = gm200_mock();
            gm200_fixture(ctx, &mut mock, from_mut(&mut pdo_cookie).cast());
            mock.map_status = status;
            mock.map_mode = mode;
            let os = ctx.dxgk_interface;
            let scope = gm200_rom::StartScope::new(&os);
            let (_, owner) = unsafe { capture_device_info(ctx, &scope) };
            unsafe { ctx.resources.decode() }.unwrap();
            assert_eq!(unsafe { map_start_bar0(ctx, owner.as_ref(), 0) }, expected);
            assert_eq!(mock.map_calls, 1);
            assert_eq!(ctx.bar0_map.read32(0), u32::MAX);
            assert_eq!(ctx.bar0_map.wdk_owned(), paired);
            assert_eq!(unsafe { release_device_info(ctx) }, 0);
            assert_eq!(mock.unmap_calls, usize::from(paired));
            assert!(!mock.bad_request);
            assert_eq!(crate::host::pool_balance(), 0);
        }
    });
}

#[test]
fn gm200_wdk_receipt_rejects_changed_owner_and_no_direct_fallback() {
    with_adapter(|ctx| {
        let mut pdo_cookie = 0u8;
        for case in 0..8 {
            let mut mock = gm200_mock();
            gm200_fixture(ctx, &mut mock, from_mut(&mut pdo_cookie).cast());
            if case == 0 {
                ctx.dxgk_interface.dxgk_cb_map_memory = None;
            }
            if case == 1 {
                ctx.dxgk_interface.dxgk_cb_unmap_memory = None;
            }
            let os = ctx.dxgk_interface;
            let scope = gm200_rom::StartScope::new(&os);
            let (_, owner) = unsafe { capture_device_info(ctx, &scope) };
            unsafe { ctx.resources.decode() }.unwrap();
            match case {
                2 => ctx.dxgk_interface.dxgk_cb_unmap_memory = Some(gm200_other_unmap),
                3 => ctx.dxgk_interface.device_handle = null_mut(),
                4 => ctx.physical_device_object = null_mut(),
                5 => crate::host::set_irql(2),
                _ => {}
            }
            let pci_status = if case == 6 { 0x4000_0001 } else { 0 };
            let receipt = if case == 7 { None } else { owner.as_ref() };
            assert_eq!(
                unsafe { map_start_bar0(ctx, receipt, pci_status) },
                NtStatus::NOT_SUPPORTED.raw()
            );
            assert_eq!((mock.map_calls, mock.unmap_calls), (0, 0));
            assert_eq!(ctx.bar0_map.read32(0), u32::MAX);
            crate::host::set_irql(0);
            ctx.dxgk_interface = os;
            assert_eq!(unsafe { release_device_info(ctx) }, 0);
            assert_eq!(crate::host::pool_balance(), 0);
        }
    });
}

#[test]
fn gm200_wdk_failed_unmap_retains_owner_and_retries_only_the_original_callback() {
    with_adapter(|ctx| {
        let mut pdo_cookie = 0u8;
        let mut mock = gm200_mock();
        gm200_fixture(ctx, &mut mock, from_mut(&mut pdo_cookie).cast());
        let os = ctx.dxgk_interface;
        let scope = gm200_rom::StartScope::new(&os);
        let (_, owner) = unsafe { capture_device_info(ctx, &scope) };
        unsafe { ctx.resources.decode() }.unwrap();
        let balance = crate::host::pool_balance();
        assert_eq!(unsafe { map_start_bar0(ctx, owner.as_ref(), 0) }, 0);
        mock.unmap_status = NtStatus::UNSUCCESSFUL.raw();
        let mut sources = 41;
        let mut children = 42;
        assert_eq!(
            unsafe {
                finish_start(
                    from_mut(ctx),
                    NtStatus::NOT_SUPPORTED.raw(),
                    &mut sources,
                    &mut children,
                )
            },
            NtStatus::NOT_SUPPORTED.raw()
        );
        assert_eq!((sources, children), (41, 42));
        assert!(ctx.bar0_map.wdk_owned());
        assert!(ctx.resources.active());
        assert_eq!(ctx.bar0_map.read32(0), u32::MAX);
        assert_eq!(crate::host::pool_balance(), balance);
        assert_eq!(mock.unmap_calls, 1);
        let si = DxgkStartInfo {
            required_dma_queue_entry: 0,
            adapter_guid: [0; 16],
            adapter_luid_low: 0,
            adapter_luid_high: 0,
        };
        assert_eq!(
            unsafe { admit_start(from_mut(ctx).cast(), &si, &os, &mut sources, &mut children) },
            Err(NtStatus::INSUFFICIENT_RESOURCES.raw())
        );
        // No direct unmap and no wrong callback can retire this owner.
        unsafe { ctx.bar0_map.unmap() };
        ctx.dxgk_interface.dxgk_cb_unmap_memory = Some(gm200_other_unmap);
        assert_eq!(
            unsafe { release_device_info(ctx) },
            NtStatus::INVALID_PARAMETER.raw()
        );
        assert_eq!(mock.unmap_calls, 1);
        ctx.dxgk_interface = os;
        crate::host::set_irql(2);
        assert_eq!(
            unsafe { release_device_info(ctx) },
            NtStatus::INVALID_PARAMETER.raw()
        );
        crate::host::set_irql(0);
        assert_eq!(mock.unmap_calls, 1);
        mock.unmap_status = 0x4000_0001;
        assert_eq!(
            unsafe { release_device_info(ctx) },
            NtStatus::UNSUCCESSFUL.raw()
        );
        assert_eq!(mock.unmap_calls, 2);
        assert!(ctx.bar0_map.wdk_owned());
        assert!(ctx.resources.active());
        mock.unmap_status = 0;
        assert_eq!(unsafe { release_device_info(ctx) }, 0);
        assert_eq!((mock.map_calls, mock.unmap_calls), (1, 3));
        assert!(!mock.bad_request);
        assert!(!ctx.bar0_map.wdk_owned());
        assert!(!ctx.resources.active());
        assert_eq!(crate::host::pool_balance(), 0);
    });
}

#[test]
fn gm200_wdk_requires_decoded_memory_and_rejects_invalid_range_before_callback() {
    with_adapter(|ctx| {
        let mut pdo_cookie = 0u8;
        let mut mock = gm200_mock();
        gm200_fixture(ctx, &mut mock, from_mut(&mut pdo_cookie).cast());
        let os = ctx.dxgk_interface;
        let scope = gm200_rom::StartScope::new(&os);
        let (_, owner) = unsafe { capture_device_info(ctx, &scope) };
        // Resource capture alone does not authorize mapping an undecoded BAR.
        assert_eq!(
            unsafe { map_start_bar0(ctx, owner.as_ref(), 0) },
            NtStatus::INVALID_PARAMETER.raw()
        );
        assert_eq!((mock.map_calls, mock.unmap_calls), (0, 0));
        unsafe { ctx.resources.decode() }.unwrap();
        // The private transport's narrowing checks must precede callback
        // invocation. These are synthetic invalid inputs, not hardware ranges.
        for (physical_address, size) in [
            (0, 4096),
            (4096, 0),
            (4096, u64::from(u32::MAX) + 1),
            (i64::MAX as u64, 2),
            (u64::MAX - 1, 4096),
        ] {
            assert_eq!(
                unsafe {
                    ctx.bar0_map.map_wdk(
                        nv_win_abi::wddm::PciResourceBar {
                            physical_address,
                            size,
                            ..Default::default()
                        },
                        os.device_handle,
                        gm200_map_mock,
                        gm200_unmap_mock,
                    )
                },
                NtStatus::INVALID_PARAMETER.raw()
            );
        }
        assert_eq!((mock.map_calls, mock.unmap_calls), (0, 0));
        assert_eq!(unsafe { release_device_info(ctx) }, 0);
        assert_eq!(crate::host::pool_balance(), 0);
    });
}

#[test]
fn gm200_wdk_other_pci_uses_original_mapping_only() {
    with_adapter(|ctx| {
        let mut pdo_cookie = 0u8;
        let mut mock = gm200_mock();
        gm200_fixture(ctx, &mut mock, from_mut(&mut pdo_cookie).cast());
        ctx.pci_snapshot.config[2] = 0xfe;
        let os = ctx.dxgk_interface;
        let scope = gm200_rom::StartScope::new(&os);
        let (_, owner) = unsafe { capture_device_info(ctx, &scope) };
        unsafe { ctx.resources.decode() }.unwrap();
        assert_eq!(unsafe { map_start_bar0(ctx, owner.as_ref(), 0) }, 0);
        assert!(!ctx.bar0_map.wdk_owned());
        assert_eq!((mock.map_calls, mock.unmap_calls), (0, 0));
        assert_eq!(unsafe { release_device_info(ctx) }, 0);
        assert_eq!(crate::host::pool_balance(), 0);
    });
}

#[test]
fn gm200_owned_rom_exact_callback_returns_metadata_only() {
    with_adapter(|ctx| {
        let mut pdo_cookie = 0u8;
        let mut mock = gm200_mock();
        gm200_fixture(ctx, &mut mock, from_mut(&mut pdo_cookie).cast());
        let os = ctx.dxgk_interface;
        let scope = gm200_rom::StartScope::new(&os);
        let (status, owner) = unsafe { capture_device_info(ctx, &scope) };
        assert_eq!(status, 0);
        let balance = crate::host::pool_balance();
        let metadata = unsafe { owner.unwrap().inspect(ctx, &gm200_identity(), 0) }.unwrap();
        assert_eq!(metadata.extent, 2048);
        assert_eq!(
            (
                metadata.devinit.devinit_tables.byte_length,
                metadata.devinit.boot_scripts.byte_length
            ),
            (16, 16)
        );
        assert_eq!(metadata.devinit.falcon_table_rom_offset, 0x400);
        assert_eq!(metadata.geometry, Err(nv_win_abi::NvStatus::NOT_SUPPORTED));
        assert_eq!(metadata.projected, Err(nv_win_abi::NvStatus::NOT_SUPPORTED));
        assert!(mock.calls >= 3);
        assert!(!mock.bad_request);
        assert_eq!(crate::host::pool_balance(), balance);
        unsafe { release_device_info(ctx) };
        assert_eq!(crate::host::pool_balance(), 0);
    });
}

#[test]
fn gm200_owned_rom_preserves_nonexact_transport_status_and_rejects_inexact_lengths() {
    use nv_win_core::gpu::pre_gsp::gm200_devinit::ExpansionRomInputError as I;
    with_adapter(|ctx| {
        let mut pdo_cookie = 0u8;
        let mut mock = gm200_mock();
        for mode in 1..=4 {
            gm200_fixture(ctx, &mut mock, from_mut(&mut pdo_cookie).cast());
            mock.mode = mode;
            mock.calls = 0;
            let os = ctx.dxgk_interface;
            let scope = gm200_rom::StartScope::new(&os);
            let (_, owner) = unsafe { capture_device_info(ctx, &scope) };
            let balance = crate::host::pool_balance();
            let result = unsafe { owner.unwrap().inspect(ctx, &gm200_identity(), 0) };
            let error = match mode {
                1 | 2 => I::InexactRead,
                3 => I::Transport(NtStatus::UNSUCCESSFUL.raw()),
                _ => I::Transport(0x4000_0001),
            };
            assert_eq!(result, Err(gm200_rom::RomError::Input(error)));
            assert_eq!(mock.calls, 1);
            assert!(!mock.bad_request);
            assert_eq!(crate::host::pool_balance(), balance);
            unsafe { release_device_info(ctx) };
            assert_eq!(crate::host::pool_balance(), 0);
        }
    });
}

#[test]
fn gm200_owned_rom_capture_rejects_owner_mismatch_and_nonexact_status() {
    with_adapter(|ctx| {
        let mut pdo_cookie = 0u8;
        let mut mock = gm200_mock();
        for case in 0..5 {
            gm200_fixture(ctx, &mut mock, from_mut(&mut pdo_cookie).cast());
            mock.status = 0;
            match case {
                0 => mock.status = NtStatus::INVALID_PARAMETER.raw(),
                1 => mock.status = 0x4000_0001,
                2 => mock.context = null_mut(),
                3 => mock.pdo = null_mut(),
                4 => ctx.dxgk_interface.dxgk_cb_read_device_space = None,
                _ => unreachable!(),
            }
            let os = ctx.dxgk_interface;
            let scope = gm200_rom::StartScope::new(&os);
            let (status, owner) = unsafe { capture_device_info(ctx, &scope) };
            assert_eq!(status, mock.status);
            assert!(owner.is_none(), "case {case}");
            assert_eq!(mock.calls, 0);
            unsafe { release_device_info(ctx) };
            assert_eq!(crate::host::pool_balance(), 0);
        }
    });
}

#[test]
fn gm200_owned_rom_reports_source_geometry_without_admitting_start() {
    with_adapter(|ctx| {
        let mut pdo_cookie = 0u8;
        let mut mock = gm200_mock();
        // Synthetic directory and descriptor only, no executable firmware.
        mock.rom[0x400..0x406].copy_from_slice(&[1, 6, 6, 1, 1, 48]);
        mock.rom[0x406..0x40c].copy_from_slice(&[4, 0, 0, 5, 0, 0]);
        for (field, value) in [
            (12, 64u32),
            (28, 256),
            (32, 4),
            (36, 260),
            (40, 64),
            (44, 64),
        ] {
            mock.rom[0x500 + field..0x504 + field].copy_from_slice(&value.to_le_bytes());
        }
        for (at, value) in [(0x63c, 80u32), (0x64c, 128), (0x654, 144)] {
            mock.rom[at..at + 4].copy_from_slice(&value.to_le_bytes());
        }
        gm200_fixture(ctx, &mut mock, from_mut(&mut pdo_cookie).cast());
        let os = ctx.dxgk_interface;
        let scope = gm200_rom::StartScope::new(&os);
        let (status, owner) = unsafe { capture_device_info(ctx, &scope) };
        assert_eq!(status, 0);
        let balance = crate::host::pool_balance();
        let meta = unsafe { owner.unwrap().inspect(ctx, &gm200_identity(), 0) }.unwrap();
        let g = meta.geometry.unwrap();
        assert_eq!((g.required_imem_end, g.initial_dmem_end), (512, 128));
        assert_eq!((g.table_word_bytes, g.script_word_bytes), (16, 16));
        let board = meta.projected.unwrap();
        assert_eq!(
            (
                board.table_start,
                board.table_end,
                board.scripts_start,
                board.scripts_end
            ),
            (128, 144, 144, 160)
        );
        assert_eq!(board.required_dmem_end, 160);
        assert!(!ctx.access.bound());
        assert_eq!((mock.map_calls, mock.unmap_calls), (0, 0));
        assert_eq!(crate::host::pool_balance(), balance);
        unsafe { release_device_info(ctx) };
        assert_eq!(crate::host::pool_balance(), 0);
    });
}

#[test]
fn gm200_owned_rom_receipt_cannot_read_after_release_or_changed_owner() {
    use gm200_rom::RomError;
    with_adapter(|ctx| {
        let mut pdo_cookie = 0u8;
        let mut mock = gm200_mock();
        for case in 0..6 {
            gm200_fixture(ctx, &mut mock, from_mut(&mut pdo_cookie).cast());
            let os = ctx.dxgk_interface;
            let scope = gm200_rom::StartScope::new(&os);
            let (_, owner) = unsafe { capture_device_info(ctx, &scope) };
            match case {
                0 => unsafe {
                    release_device_info(ctx);
                },
                1 => ctx.physical_device_object = null_mut(),
                2 => ctx.dxgk_interface.device_handle = null_mut(),
                3 => crate::host::set_irql(2),
                4 => ctx.pci_snapshot.config[2] = 0,
                5 => ctx.access.bind(),
                _ => unreachable!(),
            }
            let result = unsafe { owner.unwrap().inspect(ctx, &gm200_identity(), 0) };
            let expected = if case == 4 {
                RomError::Ineligible
            } else {
                RomError::Ownership
            };
            assert_eq!(result, Err(expected), "case {case}");
            assert_eq!(mock.calls, 0);
            crate::host::set_irql(0);
            ctx.access = Access::default();
            unsafe { release_device_info(ctx) };
            assert_eq!(crate::host::pool_balance(), 0);
        }
    });
}

#[test]
fn gm200_owned_rom_original_refusal_is_authoritative_and_other_family_is_quiet() {
    use nv_win_core::gpu::start_gate::{start_device_gate, unsupported_start_status, StartGate};
    with_adapter(|ctx| {
        let mut pdo_cookie = 0u8;
        let mut mock = gm200_mock();
        for case in 0..5 {
            gm200_fixture(ctx, &mut mock, from_mut(&mut pdo_cookie).cast());
            mock.calls = 0;
            mock.mode = 0;
            mock.rom = gm200_metadata_fixture();
            let os = ctx.dxgk_interface;
            let scope = gm200_rom::StartScope::new(&os);
            let (_, owner) = unsafe { capture_device_info(ctx, &scope) };
            let mut identity = gm200_identity();
            let mut pci_status = 0;
            match case {
                1 => mock.mode = 3,
                2 => mock.rom[0x46] = 0,
                3 => identity.arch_family = ArchFamily::Pascal,
                4 => pci_status = 0x4000_0001,
                _ => {}
            }
            assert!(matches!(
                start_device_gate(identity.arch_family),
                StartGate::Unsupported(_)
            ));
            let balance = crate::host::pool_balance();
            let mut bundle_calls=0;
            assert_eq!(
                unsafe {
                    gm200_rom::refused_status_with_bundle(
                        ctx,
                        owner,
                        &identity,
                        pci_status,
                        unsupported_start_status(),
                        || {bundle_calls+=1;Err(crate::firmware::Gm200BundleReadError::Directory(NtStatus::NOT_SUPPORTED))},
                    )
                },
                NtStatus::NOT_SUPPORTED.raw()
            );
            assert_eq!(bundle_calls, if case==0 {1} else {0});
            assert_eq!(crate::host::pool_balance(), balance);
            assert_eq!(mock.calls > 0, case < 3);
            assert!(!mock.bad_request);
            unsafe { release_device_info(ctx) };
            assert_eq!(crate::host::pool_balance(), 0);
        }
    });
}

#[test]
fn gm200_owned_rom_refuses_mismatched_pcir_and_bad_metadata() {
    use nv_win_abi::NvStatus;
    use nv_win_core::gpu::pre_gsp::gm200_devinit::ExpansionRomInputError as I;
    with_adapter(|ctx| {
        let mut pdo_cookie = 0u8;
        let mut mock = gm200_mock();
        for case in 0..2 {
            gm200_fixture(ctx, &mut mock, from_mut(&mut pdo_cookie).cast());
            mock.rom = gm200_metadata_fixture();
            mock.calls = 0;
            if case == 0 {
                mock.rom[0x46] = 0; // independent M40 PCI ID no longer matches PCIR
            } else {
                mock.rom[0] = 0; // invalid image signature
            }
            let os = ctx.dxgk_interface;
            let scope = gm200_rom::StartScope::new(&os);
            let (_, owner) = unsafe { capture_device_info(ctx, &scope) };
            let balance = crate::host::pool_balance();
            let result = unsafe { owner.unwrap().inspect(ctx, &gm200_identity(), 0) };
            let expected = if case == 0 {
                gm200_rom::RomError::Identity
            } else {
                gm200_rom::RomError::Input(I::InvalidMetadata(NvStatus::INVALID_ARGUMENT))
            };
            assert_eq!(result, Err(expected));
            assert!(mock.calls > 0);
            assert!(!mock.bad_request);
            assert_eq!(crate::host::pool_balance(), balance);
            unsafe { release_device_info(ctx) };
            assert_eq!(crate::host::pool_balance(), 0);
        }
    });
}

#[test]
fn gm200_owned_rom_allocation_failure_is_fail_closed_without_callback() {
    with_adapter(|ctx| {
        let mut pdo_cookie = 0u8;
        let mut mock = gm200_mock();
        gm200_fixture(ctx, &mut mock, from_mut(&mut pdo_cookie).cast());
        let os = ctx.dxgk_interface;
        let scope = gm200_rom::StartScope::new(&os);
        let (_, owner) = unsafe { capture_device_info(ctx, &scope) };
        let balance = crate::host::pool_balance();
        crate::host::fail_next_allocation();
        assert_eq!(
            unsafe { owner.unwrap().inspect(ctx, &gm200_identity(), 0) },
            Err(gm200_rom::RomError::Allocation)
        );
        assert_eq!(mock.calls, 0);
        assert_eq!(crate::host::pool_balance(), balance);
        unsafe { release_device_info(ctx) };
        assert_eq!(crate::host::pool_balance(), 0);
    });
}

#[test]
fn gsp_failure_aborts_before_publication_and_releases_its_mapping() {
    use nv_win_abi::{wddm::PciResourceBar, NvStatus};
    use nv_win_core::gpu::AdapterLifecycle;
    with_adapter(|ctx| {
        let base = crate::host::pool_balance();
        ctx.gsp_session = unsafe { GspRuntimeSession::alloc_uninit() };
        assert!(!ctx.gsp_session.is_null());
        let session = ctx.gsp_session;
        for marked in [0, 1, 5] {
            let expected = if marked == 0 {
                NtStatus::INSUFFICIENT_RESOURCES
            } else {
                NtStatus::UNSUCCESSFUL
            };
            ctx.marked_objects.store(marked, Ordering::Release);
            for n in [
                1,
                0x1c,
                0x1f,
                0x2f,
                0x40,
                0x51,
                0x56,
                0x63,
                0x65,
                0x10006,
                u32::MAX,
            ] {
                let bar = PciResourceBar {
                    physical_address: 0x10000,
                    size: 4096,
                    ..Default::default()
                };
                ctx.bar0_map = unsafe { MappedBar0::map(bar) }.unwrap();
                ctx.adapter.lifecycle = AdapterLifecycle::Started;
                ctx.access.bind();
                let mut calls = 0;
                let st = unsafe {
                    start_gsp(ctx, |s, io| {
                        calls += 1;
                        assert_eq!(s as *mut _, session);
                        assert_eq!(io.read32(0), 0);
                        s.shm_dma = crate::dma::DmaAllocation::alloc_coherent(4096, u64::MAX);
                        assert!(s.shm_dma.is_some());
                        Err(NvStatus(n))
                    })
                };
                assert_eq!(st, Err(expected));
                assert_eq!(calls, 1);
                assert_eq!(ctx.adapter.lifecycle, AdapterLifecycle::Stopped);
                assert!(!ctx.access.bound());
                assert_eq!(ctx.bar0_map.read32(0), u32::MAX);
                assert_eq!(ctx.marked_objects.load(Ordering::Acquire), marked);
                assert!(unsafe { (*session).shm_dma.is_none() });
                assert_eq!(crate::host::pool_balance(), base + 1);
            }
        }
        unsafe { GspRuntimeSession::destroy(session) };
        ctx.gsp_session = null_mut();
        assert_eq!(crate::host::pool_balance(), base);
    });
}

#[test]
fn gsp_start_requires_a_session_and_never_reuses_device_owned_dma() {
    with_adapter(|ctx| {
        let base = crate::host::pool_balance();
        let missing = unsafe { start_gsp(ctx, |_, _| panic!("missing session")) };
        assert_eq!(missing, Err(NtStatus::INSUFFICIENT_RESOURCES));
        ctx.gsp_session = unsafe { GspRuntimeSession::alloc_uninit() };
        assert!(!ctx.gsp_session.is_null());
        let ptr = ctx.gsp_session;
        let result = unsafe {
            start_gsp(ctx, |s, _| {
                s.shm_dma = crate::dma::DmaAllocation::alloc_coherent(4096, u64::MAX);
                s.fsp_sent = true;
                Err(nv_win_abi::NvStatus::TIMEOUT)
            })
        };
        assert_eq!(result, Err(NtStatus::INSUFFICIENT_RESOURCES));
        assert_eq!(crate::host::pool_balance(), base + 2);
        let repeated = unsafe { start_gsp(ctx, |_, _| panic!("live DMA was reused")) };
        assert_eq!(repeated, Err(NtStatus::INSUFFICIENT_RESOURCES));
        assert!(unsafe { (*ptr).shm_dma.is_some() });
        assert_eq!(crate::host::pool_balance(), base + 2);
        // The host fixture has no DMA engine.
        unsafe { (*ptr).fsp_sent = false };
        let ok = unsafe {
            start_gsp(ctx, |s, _| {
                s.release_inactive();
                s.ready = true;
                Ok(())
            })
        };
        assert_eq!(ok, Ok(()));
        assert!(unsafe { (*ptr).ready });
        assert!(!ctx.access.bound());
        unsafe {
            (*ptr).ready = false;
            GspRuntimeSession::destroy(ptr)
        };
        ctx.gsp_session = null_mut();
        assert_eq!(crate::host::pool_balance(), base);
    });
}

// 621.01 VFIO, the same 16 bytes occur in both UUID controls and the
// UMDRIVERPRIVATE reply at +15cb. Exercise the DDI rather than a codec.
#[test]
fn adapter_query_uses_registered_identity_after_each_start() {
    with_adapter(|ctx| {
        let mut out = std::vec![0x77u8; UMDRIVERPRIVATE_SIZE_621];
        for marker in [0x35, 0xc9] {
            ctx.rm_server.register_gpu(0x600, 0x9000_0000).unwrap();
            ctx.rm_server.attach_gpu();
            ctx.rm_server
                .complete_gpu_init(nv_win_abi::NvStatus::OK, [marker; 16]);
            let mut q: DxgkArgQueryAdapterInfo = unsafe { core::mem::zeroed() };
            q.r#type = QueryAdapterInfoType::UmDriverPrivate as u32;
            q.output_data = out.as_mut_ptr().cast();
            q.output_data_size = out.len() as u32;
            let status = unsafe { dxgk_ddi_query_adapter_info(from_mut(ctx).cast(), &mut q) };
            assert_eq!(status, NtStatus::SUCCESS.raw());
            assert_eq!(out[0x15cb..0x15db], [marker; 16]);
            ctx.rm_server.unregister_gpu();
        }
    });
}

#[test]
fn stop_revokes_gpu_registration_even_without_live_gsp() {
    with_adapter(|ctx| {
        ctx.rm_server.register_gpu(0x600, 0x9000_0000).unwrap();
        ctx.rm_server.attach_gpu();
        ctx.rm_server
            .complete_gpu_init(nv_win_abi::NvStatus::OK, [0x11; 16]);
        let status = unsafe { dxgk_ddi_stop_device(from_mut(ctx).cast()) };
        assert_eq!(status, NtStatus::SUCCESS.raw());
        assert_eq!(ctx.rm_server.gpu_id(), u32::MAX);
    });
}

// 1400F6871 rolls back the instance. None of the 1400F7D10 stage
// writers has run when KGSP fails in 1400F5740.
#[test]
fn early_gsp_failure_revokes_the_instance_without_publishing_a_stage_result() {
    with_adapter(|ctx| {
        use nv_win_abi::NvStatus;
        ctx.rm_server.register_gpu(0x600, 0x9000_0000).unwrap();
        ctx.rm_server.attach_gpu();
        let missing = unsafe { start_gsp(ctx, |_, _| panic!("missing session")) };
        assert_eq!(missing, Err(NtStatus::INSUFFICIENT_RESOURCES));
        let mut response = [0xa5; 8];
        response[..4].copy_from_slice(&0x600u32.to_le_bytes());
        let status = ctx
            .rm_server
            .dispatch_control_params(None, 0, 0, 0x203, &mut response);
        assert_eq!(status, NvStatus(0x40));
        assert_eq!(response[4..], [0xa5; 4]);
        let mut ids = [0; 128];
        assert_eq!(
            ctx.rm_server
                .dispatch_control_params(None, 0, 0, 0x201, &mut ids),
            NvStatus::OK
        );
        assert_eq!(ids, [0xff; 128]);
    });
}

#[test]
fn id_list_controls_retain_inputs_and_release_temporary_storage() {
    use nv_win_abi::NvStatus;
    with_adapter(|ctx| {
        let initial = crate::host::pool_balance();
        let rm = &mut ctx.rm_server;
        rm_pool::initialize(rm);
        rm.register_gpu(0x600, 0x8000_0000).unwrap();
        for instance in [false, true] {
            if instance {
                rm.attach_gpu();
            }
            for (op, len) in [(0x215, 132usize), (0x216, 128), (0x289, 4)] {
                let mut data = [0xff; 132];
                data[128..].fill(0xa5);
                let mut query = |first: u32, expected: NvStatus| {
                    data[..4].copy_from_slice(&first.to_le_bytes());
                    let before = data;
                    assert_eq!(
                        rm.dispatch_control_params(None, 0, 0, op, &mut data[..len]),
                        expected
                    );
                    assert_eq!(data, before);
                    assert_eq!(crate::host::pool_balance(), initial);
                };
                crate::host::fail_next_allocation();
                if op != 0x289 {
                    query(0xffff, NvStatus::OK);
                }
                query(u32::MAX, NvStatus(0x51));
                query(0x700, NvStatus::INVALID_ARGUMENT);
                query(
                    0x600,
                    if op == 0x216 && !instance {
                        NvStatus::INVALID_ARGUMENT
                    } else {
                        NvStatus::OK
                    },
                );
                query(
                    u32::MAX,
                    if op == 0x289 {
                        NvStatus::INVALID_ARGUMENT
                    } else {
                        NvStatus::OK
                    },
                );
                query(
                    0xffff,
                    if op == 0x289 {
                        NvStatus::INVALID_ARGUMENT
                    } else {
                        NvStatus::OK
                    },
                );
            }
        }
    });
}

#[test]
fn device_group_lifetime_on_probe_and_firmware_failures() {
    use nv_win_abi::NvStatus;
    with_adapter(|ctx| {
        let initial = crate::host::pool_balance();
        rm_pool::initialize(&mut ctx.rm_server);
        ctx.rm_server.register_gpu(0x600, 0).unwrap();
        crate::host::fail_next_allocation();
        assert_eq!(
            ctx.device_group.begin(&mut ctx.rm_server),
            Err(NvStatus(0x51))
        );
        assert_eq!(ctx.rm_server.device_groups().active(), 0);
        assert_eq!(crate::host::pool_balance(), initial);
        for path in 0..3 {
            let i = ctx.device_group.begin(&mut ctx.rm_server).unwrap();
            assert_eq!(i, 0);
            assert_eq!(crate::host::pool_balance(), initial + 1);
            assert_eq!(ctx.rm_server.device_groups().active(), 1);
            assert_eq!(ctx.rm_server.device_groups().membership(i), Some(1));
            assert_eq!(
                ctx.device_group.begin(&mut ctx.rm_server),
                Err(NvStatus::STATE_IN_USE)
            );
            if path == 0 {
                unsafe { release_device_info(ctx) };
            } else {
                ctx.rm_server.attach_instance(i);
                if path == 1 {
                    assert_eq!(
                        unsafe { start_gsp(ctx, |_, _| panic!("missing session")) },
                        Err(NtStatus::INSUFFICIENT_RESOURCES)
                    );
                } else {
                    ctx.rm_server.complete_gpu_init(NvStatus::OK, [4; 16]);
                    assert_eq!(
                        unsafe { dxgk_ddi_stop_device(from_mut(ctx).cast()) },
                        NtStatus::SUCCESS.raw()
                    );
                }
            }
            assert_eq!(
                ctx.rm_server.gpu_id(),
                if path == 2 { u32::MAX } else { 0x600 }
            );
            assert_eq!(ctx.rm_server.device_groups().count(), 0);
            assert_eq!(ctx.rm_server.device_groups().membership(i), Some(0));
            assert_eq!(ctx.rm_server.device_groups().active(), 0);
            assert_eq!(crate::host::pool_balance(), initial);
            unsafe { release_device_info(ctx) };
            assert_eq!(crate::host::pool_balance(), initial);
        }
    });
}

#[test]
fn existing_system_memory_uses_os_build_before_allocation_publication() {
    with_adapter(|ctx| {
        for tag in [0x4e56_4458u32, 0x4e56_474c] {
            for (attrs, usage, selectors) in
                [(0, 0, [1, 1, 1]), (2, 0, [3, 3, 1]), (0, 4, [3, 3, 1])]
            {
                ctx.platform.os.major = 10;
                ctx.platform.os.build = 17069;
                let mut p = private_allocation(selectors);
                p[12..16].copy_from_slice(&tag.to_le_bytes());
                p[0x10] = attrs;
                p[0x13] = 1;
                p[0x20] = usage;
                let saved = p;
                let mut info: DxgkAllocationInfo = unsafe { core::mem::zeroed() };
                info.private_driver_data_size = p.len() as u32;
                info.p_private_driver_data = p.as_mut_ptr().cast();
                info.flags = 0x100;
                let result = unsafe { create_allocation_record(ctx, &mut info) };
                if result.is_ok() {
                    unsafe { release_allocation_record(ctx, info.h_allocation) };
                }
                assert_eq!(result, Err(NtStatus::INVALID_PARAMETER));
                assert!(info.h_allocation.is_null());
                assert_eq!(info.flags, 0x100);
                assert_eq!(info.p_private_driver_data, p.as_mut_ptr().cast());
                assert_eq!(p, saved);
            }
        }
    });
}

#[test]
fn allocation_placement_uses_provider_instead_of_adapter_version() {
    with_adapter(|ctx| {
        for (adapter, provider, attrs, usage, expected) in [
            (0x3000, 0x2fff, 0u64, 4u32, 1u8),
            (0x2fff, 0x3000, 0, 4, 2),
            (0x3000, 0x3000, 0x800, 4, 1),
            (0x3000, 0x2fff, 0, 0x0100_0014, 2),
            (0x3000, 0x2fff, 0, 0x0104_0014, 1),
        ] {
            ctx.model = driver_settings::DeviceModel::existing(adapter, provider);
            let mut p = private_allocation([2, 2, 2]);
            p[0x10..0x18].copy_from_slice(&attrs.to_le_bytes());
            p[0x20..0x24].copy_from_slice(&usage.to_le_bytes());
            let mut info: DxgkAllocationInfo = unsafe { core::mem::zeroed() };
            info.private_driver_data_size = p.len() as u32;
            info.p_private_driver_data = p.as_mut_ptr().cast();
            unsafe { create_allocation_record(ctx, &mut info) }.unwrap();
            unsafe { release_allocation_record(ctx, info.h_allocation) };
            let mask = if expected == 1 { 2 } else { 1 };
            assert_eq!(
                (
                    info.supported_read_segment_set,
                    info.supported_write_segment_set
                ),
                (mask, mask)
            );
            assert_eq!([p[0x72], p[0x76], p[0x7a]], [expected; 3]);
        }
    });
}

fn build_paging_callback(ctx: &mut WddmAdapterContext, q: &mut DxgkArgBuildPagingBuffer) -> i32 {
    unsafe { dxgk_ddi_build_paging_buffer(from_mut(ctx).cast(), from_mut(q).cast()) }
}

fn residency_case(run: impl FnOnce(&mut WddmAdapterContext, &mut DxgkArgBuildPagingBuffer) + Send) {
    with_adapter(move |ctx| {
        ctx.access.bind();
        let mut c = context(ctx);
        c.node_ordinal = 2;
        let mut private = private_allocation([2; 3]);
        private[0x112..0x116].copy_from_slice(&0x5000u32.to_le_bytes());
        private[0xe6..0xee].copy_from_slice(&0x1234_5678_abcd_ef01u64.to_le_bytes());
        let mut info = from_private(&mut private);
        unsafe { create_allocation_record(ctx, &mut info) }.unwrap();
        let mut arg: DxgkArgBuildPagingBuffer = unsafe { core::mem::zeroed() };
        #[repr(align(4096))]
        struct Page([u8; 4096]);
        let mut dma = Page([0; 4096]);
        let mut data = [0u64; paging::PRIVATE_SIZE / 8];
        arg.p_dma_buffer = dma.0.as_mut_ptr().cast();
        arg.dma_size = dma.0.len() as u32;
        arg.p_dma_buffer_private_data = data.as_mut_ptr().cast();
        arg.dma_buffer_private_data_size = paging::PRIVATE_SIZE as u32;
        arg.dma_buffer_gpu_va = 0x400000;
        arg.operation = 15;
        arg.h_system_context = from_mut(&mut c).cast();
        arg.payload[0] = info.h_allocation as u64;
        arg.payload[1] = 2;
        arg.payload[2] = 0x4000;
        run(ctx, &mut arg);
        unsafe { release_allocation_record(ctx, info.h_allocation) };
    });
}

#[test]
fn residency_followup_consumes_pages_even_without_dma() {
    residency_case(|ctx, q| {
        q.multipass_offset = 6;
        assert_eq!(build_paging_callback(ctx, q), 0);
        assert_eq!(q.multipass_offset, 11);
        assert_eq!(build_paging_callback(ctx, q), 0);
        assert_eq!(q.multipass_offset, 11);
    });
}

fn reopened_address(ctx: &mut WddmAdapterContext, a: Pvoid) -> u64 {
    let d = create_owner_device(from_mut(ctx).cast(), null_mut(), 0).unwrap();
    resolve_to(ctx, a, 0);
    let mut p = [[0u8; 0x24a]];
    let mut items = open_items(&mut p);
    assert_eq!(try_open(d, &mut items, 0, 1), 0);
    try_close(d, &[items[0].h_device_specific_allocation]);
    assert_eq!(unsafe { dxgk_ddi_destroy_device(d) }, 0);
    u64::from_le_bytes(p[0][0xe6..0xee].try_into().unwrap())
}

#[test]
fn residency_registration_survives_eviction_in_reopened_descriptor() {
    residency_case(|ctx, q| {
        let a = q.payload[0] as Pvoid;
        let before = reopened_address(ctx, a);
        q.payload[2] = 0x2_0000_4000;
        q.payload[3] = 1;
        let p = q.p_dma_buffer;
        let capacity = q.dma_size;
        let reg = build_paging_callback(ctx, q);
        let active = unsafe { allocation::registration(ctx, a) }.unwrap();
        let registered = reopened_address(ctx, a);
        let mid = q.multipass_offset;
        q.multipass_offset = 0;
        q.payload[3] = 0;
        let release = build_paging_callback(ctx, q);
        let evicted = reopened_address(ctx, a);
        let inactive = unsafe { allocation::registration(ctx, a) }.unwrap();
        assert_eq!(
            (active.address, active.members, active.segment),
            ([q.payload[2]; 2], 1, 2)
        );
        assert_eq!(
            (inactive.address, inactive.members, inactive.segment),
            ([0; 2], 0, 15)
        );
        assert_eq!(before, 0x1234_5678_abcd_ef01);
        assert_eq!((reg, release), (0, 0));
        assert_eq!((registered, evicted), (q.payload[2], q.payload[2]));
        assert_eq!((mid, q.multipass_offset), (10, 10));
        assert_eq!((q.p_dma_buffer, q.dma_size), (p, capacity));
        assert_eq!(
            unsafe { (*a.cast::<allocation::Backing>()).refs.count() },
            2
        );
    });
}

#[test]
fn residency_rejection_drops_lookup_pin_without_publishing_state() {
    residency_case(|ctx, q| {
        let a = q.payload[0] as Pvoid;
        let b = a.cast::<allocation::Backing>();
        let initial = unsafe { allocation::registration(ctx, a) }.unwrap();
        q.multipass_offset = 1;
        q.payload[3] = 1;
        crate::host::set_irql(2);
        let failed = build_paging_callback(ctx, q);
        crate::host::set_irql(0);
        assert_eq!(failed, NtStatus::UNSUCCESSFUL.raw());
        assert_eq!(unsafe { (*b).refs.count() }, 2);
        let d = create_owner_device(from_mut(ctx).cast(), null_mut(), 0).unwrap();
        resolve_to(ctx, a, 0);
        let mut p = [[0; 0x24a]];
        let mut items = open_items(&mut p);
        assert_eq!(try_open(d, &mut items, 0, 0), 0);
        assert_eq!(build_paging_callback(ctx, q), NtStatus::NOT_SUPPORTED.raw());
        assert_eq!(q.multipass_offset, 1);
        assert_eq!(unsafe { allocation::registration(ctx, a) }, Some(initial));
        assert_eq!(unsafe { (*b).refs.count() }, 3);
        unsafe { release_allocation_record(ctx, a) };
        assert_eq!(
            build_paging_callback(ctx, q),
            NtStatus::INVALID_PARAMETER.raw()
        );
        assert_eq!(q.multipass_offset, 1);
        assert_eq!(unsafe { (*b).refs.count() }, 1);
        try_close(d, &[items[0].h_device_specific_allocation]);
        assert_eq!(unsafe { dxgk_ddi_destroy_device(d) }, 0);
        assert!(unsafe { allocation::registration(ctx, a) }.is_none());
        assert_eq!(crate::host::pool_balance(), 0);
    });
}

#[test]
fn residency_registration_rejects_foreign_context_before_lookup() {
    residency_case(|ctx, q| {
        let mut other = context(ctx);
        let original = q.h_system_context;
        q.payload[3] = 1;
        for member in [0, 1] {
            other.adapter = if member == 0 {
                null_mut()
            } else {
                from_mut(ctx)
            };
            other.physical_adapter = member;
            q.h_system_context = from_mut(&mut other).cast();
            assert_eq!(
                build_paging_callback(ctx, q),
                NtStatus::INVALID_PARAMETER.raw()
            );
            assert_eq!(q.multipass_offset, 0);
        }
        q.h_system_context = original;
        assert_eq!(build_paging_callback(ctx, q), 0);
        assert_eq!(q.multipass_offset, 10);
    });
}

#[repr(align(4096))]
struct PagingBytes([u32; 1024]);

fn build_args(
    dma: &mut PagingBytes,
    data: &mut [u8; paging::PRIVATE_SIZE],
    c: &mut WddmContextWrapper,
    op: u32,
) -> DxgkArgBuildPagingBuffer {
    let mut q: DxgkArgBuildPagingBuffer = unsafe { core::mem::zeroed() };
    q.h_system_context = from_mut(c).cast();
    q.p_dma_buffer = dma.0.as_mut_ptr().cast();
    q.dma_size = 4096;
    q.p_dma_buffer_private_data = data.as_mut_ptr().cast();
    q.dma_buffer_private_data_size = data.len() as u32;
    q.dma_buffer_gpu_va = 0x400000;
    q.operation = op;
    q
}

fn private_word(data: &[u8], at: usize) -> u32 {
    u32::from_le_bytes(data[at..at + 4].try_into().unwrap())
}

#[test]
fn paging_signals_cross_both_callbacks_with_zero_private_used() {
    with_adapter(|ctx| {
        ctx.access.bind();
        let mut trace = InterruptTrace::default();
        set_trace(ctx, &mut trace);
        ctx.hw_exec = unsafe { HwExecManager::alloc_uninit() };
        assert!(!ctx.hw_exec.is_null());
        ctx.preemption_caps.update_architecture(0x1b0, 2);
        let mut c = context(ctx);
        c.node_ordinal = 2;
        c.policy.class = 0;
        let mut page = PagingBytes([0; 1024]);
        let mut data = [0xa5; paging::PRIVATE_SIZE];
        let mut q = build_args(&mut page, &mut data, &mut c, 16);
        let mut writes = [[0u32; 4]; 3];
        for (i, write) in writes.iter_mut().enumerate() {
            // VidMm supplies the same origin with a new cursor.
            q.dma_buffer_write_offset = i as u32 * 28;
            q.dma_size = 4096 - q.dma_buffer_write_offset;
            q.payload[0] = 0x1_0040_0000 + 8 * i as u64;
            q.payload[1] = 0x2_0000_0001 + i as u64;
            assert_eq!(build_paging_callback(ctx, &mut q), 0);
            assert_eq!(q.dma_size, 4096 - i as u32 * 28);
            assert_eq!(
                q.p_dma_buffer as usize - page.0.as_ptr() as usize,
                (i + 1) * 28
            );
            assert_eq!(q.p_dma_buffer_private_data, data.as_mut_ptr().cast());
            assert_eq!(q.dma_buffer_private_data_size, paging::PRIVATE_SIZE as u32);
            *write = [4, 0xf0, 0x388, 0x39c].map(|at| private_word(&data, at));
        }
        let mut s: DxgkArgSubmitCommandVirtual = unsafe { core::mem::zeroed() };
        s.h_context = q.h_system_context;
        s.dma_buffer_virtual_address = q.dma_buffer_gpu_va;
        s.dma_buffer_size = 84;
        s.dma_buffer_private_data = q.p_dma_buffer_private_data;
        s.flags = 1;
        s.submission_fence_id = 49;
        s.node_ordinal = 2;
        let lane = gp_lane(2, 0).unwrap();
        ctx.lanes[lane].submitted.store(48, Ordering::Release);
        ctx.lanes[lane].completed.store(48, Ordering::Release);
        let submit = unsafe {
            dxgk_ddi_submit_command_virtual(from_mut(ctx).cast(), from_mut(&mut s).cast())
        };
        let record = ctx.d3d_q[0].pre_n;
        let entries: [u64; 3] = ctx.d3d_q[0].pre_gp[..3].try_into().unwrap();
        unsafe { service_deferred_submissions(ctx) };
        unsafe { ExFreePoolWithTag(ctx.hw_exec.cast(), NVWIN_POOL_TAG) };
        ctx.hw_exec = null_mut();
        assert_eq!(submit, 0);
        assert_eq!(record, 3);
        assert_eq!(entries, [0, 28, 56].map(|i| (7u64 << 42) | (0x400000 + i)));
        assert_eq!(ctx.lanes[lane].completed.load(Ordering::Acquire), 48);
        assert!(trace.packets.is_empty());
        assert_eq!(
            writes,
            [[28, 1, 0x4000, 1], [28, 2, 0x4000, 2], [28, 3, 0x4000, 3]]
        );
        for (i, &words) in page.0[..21].as_chunks::<7>().0.iter().enumerate() {
            assert_eq!(
                words,
                [
                    0x20048090,
                    1,
                    0x400000 + 8 * i as u32,
                    1 + i as u32,
                    2,
                    0x200180c0,
                    0x0800004c
                ]
            );
        }
    })
}

#[test]
fn paging_failed_first_signal_initializes_private_state_without_advancing_sequence() {
    with_adapter(|ctx| {
        ctx.access.bind();
        let mut c = context(ctx);
        c.node_ordinal = 2;
        let mut page = PagingBytes([0xa5; 1024]);
        let mut data = [0x5a; paging::PRIVATE_SIZE];
        let mut q = build_args(&mut page, &mut data, &mut c, 16);
        q.payload[0] = 0x800000;
        q.payload[1] = 7;
        let start = q.p_dma_buffer;
        q.dma_size = 40;
        assert_eq!(build_paging_callback(ctx, &mut q) as u32, 0xc01e0001);
        assert_eq!(q.p_dma_buffer, start);
        assert_eq!(page.0, [0xa5; 1024]);
        assert_eq!(
            [0, 4, 0x38, 0xf0, 0x388, 0x39c].map(|i| private_word(&data, i)),
            [0, 0, 0x400000, 0, 0x4000, 1]
        );
        q.dma_size = 44;
        assert_eq!(build_paging_callback(ctx, &mut q), 0);
        assert_eq!(private_word(&data, 0x39c), 1);
    })
}

// Controlled channel observations, never a real hardware submission. The
// same private block is reused and then overwritten before retirement.
#[test]
fn paging_retirement_uses_both_private_snapshots_before_coalescing_dpc_requests() {
    with_adapter(|ctx| {
        let mut trace = InterruptTrace::default();
        set_trace(ctx, &mut trace);
        ctx.hw_exec = unsafe { HwExecManager::alloc_uninit() };
        assert!(!ctx.hw_exec.is_null());
        let mut c = context(ctx);
        c.policy.class = 0;
        c.node_ordinal = 2;
        let lane = 16;
        let mut p = [0u8; paging::PRIVATE_SIZE];
        for fence in [49, 55] {
            assert_eq!(enqueue_paging_fill(ctx, &mut c, &mut p, fence), 0);
        }
        p.fill(0x5a);
        // Isolate the production retirement code from channel dispatch.
        let mut semaphore = 48u64;
        let hw = unsafe { &mut *ctx.hw_exec };
        let ch = &mut hw.channels[0];
        ch.node_ordinal = 2;
        ch.chan_handle = 1;
        ch.context_handle = c.handle;
        ch.in_use = true;
        ch.ready = true;
        ch.sem_cpu_va
            .store(from_mut(&mut semaphore) as u64, Ordering::Release);
        ch.submitted_fence.store(55, Ordering::Release);
        ch.notified_fence.store(48, Ordering::Release);
        let records = &mut ctx.tracking[lane];
        for ticket in 0..2 {
            assert!(records.begin_issue(ticket, 1, 7));
            assert!(records.end_issue(ticket, false));
        }
        crate::host::trace_begin();
        retire_submissions(
            CompletionTarget {
                interface: &ctx.dxgk_interface,
                dpc: &ctx.dpc,
                lane: &ctx.lanes[lane],
                index: lane,
                emulator: ctx.emulator,
            },
            records,
            Some(hw),
            &mut ctx.paging_batches.progress,
            &ctx.paging_events,
        );
        assert_eq!(records.outstanding(), 2);
        assert_eq!(ctx.paging_batches.progress.completed, [0; 8]);
        hw.channels[0].notified_fence.store(55, Ordering::Release);
        retire_submissions(
            CompletionTarget {
                interface: &ctx.dxgk_interface,
                dpc: &ctx.dpc,
                lane: &ctx.lanes[lane],
                index: lane,
                emulator: ctx.emulator,
            },
            records,
            Some(hw),
            &mut ctx.paging_batches.progress,
            &ctx.paging_events,
        );
        assert_eq!(trace.packets, [[1, 49, 2, 0, 0, 0], [1, 55, 2, 0, 0, 0]]);
        assert_eq!(trace.dpcs, 1);
        let calls = crate::host::trace_end();
        unsafe { ExFreePoolWithTag(ctx.hw_exec.cast(), NVWIN_POOL_TAG) };
        ctx.hw_exec = null_mut();
        assert_eq!(records.outstanding(), 0);
        assert_eq!(records.cursors().fence, 55);
        assert_eq!(
            ctx.paging_batches.progress.completed,
            [2, 0, 0, 0, 0, 0, 0, 0]
        );
        let events: std::vec::Vec<_> = calls.iter().filter(|r| r.0 == 7).collect();
        // High sequence 1 then 2. Cleanup for 1 sees 2, raises both
        // events and writes 1. Cleanup for 2 sees 1 and raises only one.
        assert_eq!(events.len(), 3);
        assert_eq!(events[0].1, events[2].1);
        assert_ne!(events[0].1, events[1].1);
    });
}

unsafe extern "system" fn dpc_notify(handle: Handle) {
    unsafe { (*handle.cast::<InterruptTrace>()).delivered += 1 };
}
unsafe extern "system" fn already_queued(handle: Handle) -> u8 {
    unsafe { (*handle.cast::<InterruptTrace>()).dpcs += 1 };
    0
}
fn invoke_dpc(ctx: &mut WddmAdapterContext) {
    crate::host::set_irql(2);
    unsafe { dxgk_ddi_dpc_routine(from_mut(ctx).cast()) };
    crate::host::set_irql(0);
}
fn stage_completion(ctx: &mut WddmAdapterContext, index: usize, fence: u32, finished: bool) -> u32 {
    let lane = &ctx.lanes[index];
    let records = &mut ctx.tracking[index];
    let seq = records.cursors().submitted.wrapping_add(1);
    let ticket = accept_submission(lane, records, seq, fence, 7, true);
    assert!(records.begin_issue(ticket, 1, 10));
    assert!(records.end_issue(ticket, finished));
    ticket
}
fn run_completion(ctx: &mut WddmAdapterContext, index: usize) {
    let _lock = unsafe { ctx.state_lock.lock_raise_to_dpc() };
    retire_submissions(
        CompletionTarget {
            interface: &ctx.dxgk_interface,
            dpc: &ctx.dpc,
            lane: &ctx.lanes[index],
            index,
            emulator: ctx.emulator,
        },
        &mut ctx.tracking[index],
        unsafe { ctx.hw_exec.as_ref() },
        &mut ctx.paging_batches.progress,
        &ctx.paging_events,
    );
}
fn emit_fence(ctx: &mut WddmAdapterContext, node: u32, fence: u32) {
    let i = gp_lane(node, 0).unwrap();
    stage_completion(ctx, i, fence, true);
    run_completion(ctx, i);
}

#[test]
fn dpc_requires_a_delivered_interrupt_and_only_consumes_it_once() {
    with_adapter(|ctx| {
        let mut trace = InterruptTrace::default();
        set_trace(ctx, &mut trace);
        ctx.dxgk_interface.dxgk_cb_notify_dpc = Some(dpc_notify);
        invoke_dpc(ctx);
        let idle = trace.delivered;
        trace.fail_sync = true;
        emit_fence(ctx, 0, 1);
        invoke_dpc(ctx);
        let failed = trace.delivered;
        trace.fail_sync = false;
        run_completion(ctx, 0);
        emit_fence(ctx, 2, 49);
        invoke_dpc(ctx);
        let first = trace.delivered;
        invoke_dpc(ctx);
        assert_eq!(trace.dpcs, 2);
        assert_eq!((idle, failed, first, trace.delivered), (0, 0, 1, 1));
        assert_eq!(ctx.wddm_state.dpcs_completed, 1);
    });
}

#[test]
fn preempt_and_dma_updates_retain_pending_when_queue_reports_false() {
    with_adapter(|ctx| {
        let mut trace = InterruptTrace::default();
        set_trace(ctx, &mut trace);
        ctx.dxgk_interface.dxgk_cb_notify_dpc = Some(dpc_notify);
        ctx.dxgk_interface.dxgk_cb_queue_dpc = Some(already_queued);
        submit_preempt(ctx, 0, 3);
        invoke_dpc(ctx);
        let preempted = trace.delivered;
        emit_fence(ctx, 2, 49);
        invoke_dpc(ctx);
        let completed = trace.delivered;
        invoke_dpc(ctx);
        assert_eq!((trace.packets.len(), trace.dpcs), (2, 2));
        assert_eq!((preempted, completed, trace.delivered), (1, 2, 2));
    });
}

#[test]
fn dpc_suppression_retains_the_pending_report_for_an_eligible_pass() {
    with_adapter(|ctx| {
        let mut trace = InterruptTrace::default();
        set_trace(ctx, &mut trace);
        ctx.dxgk_interface.dxgk_cb_notify_dpc = Some(dpc_notify);
        emit_fence(ctx, 0, 2);
        for (phase, reason) in [(2, 1), (3, 1), (1, 2), (2, 2), (2, 3), (3, 3)] {
            ctx.access = Access::new(true, phase, reason, 0);
            invoke_dpc(ctx);
        }
        let suppressed = trace.delivered;
        ctx.access = Access::new(true, 3, 2, 0);
        invoke_dpc(ctx);
        assert_eq!((suppressed, trace.delivered), (0, 1));
    });
}

#[test]
fn virtual_fill_null_allocation_emits_two_passes_and_advances_only_once() {
    with_adapter(|ctx| {
        ctx.access.bind();
        let mut c = context(ctx);
        c.node_ordinal = 2;
        let mut page = PagingBytes([0x5a5a5a5a; 1024]);
        let mut p = [0xa5; paging::PRIVATE_SIZE];
        let mut q = build_args(&mut page, &mut p, &mut c, 9);
        q.payload[2] = 4096;
        q.payload[3] = 0x44332211;
        q.payload[4] = 0x1_0040_0000;
        let start = q.p_dma_buffer;
        let result = build_paging_callback(ctx, &mut q);
        let used = q.p_dma_buffer as usize - start as usize;
        assert_eq!((result, used, q.multipass_offset), (0, 168, 2));
        assert_eq!(&page.0[6..9], &[0x3e088889, 0x3e4ccccd, 0x03336654]);
        assert_eq!(&page.0[27..30], &[0x3e888889, 0x3d888889, 0x03335466]);
        assert_eq!((page.0[17], page.0[38], page.0[42]), (256, 256, 0x5a5a5a5a));
        assert_eq!((private_word(&p, 4), private_word(&p, 0xf0)), (168, 1));
        q.dma_buffer_write_offset = 168;
        assert_eq!(build_paging_callback(ctx, &mut q), 0);
        assert_eq!(
            (q.p_dma_buffer as usize - start as usize, q.multipass_offset),
            (168, 2)
        );
        assert_eq!((private_word(&p, 0x39c), private_word(&p, 0xf0)), (2, 1));
    });
}

#[test]
fn virtual_fill_uses_the_normalized_unit_and_stored_private_format() {
    with_adapter(|ctx| {
        ctx.access.bind();
        let mut c = context(ctx);
        c.node_ordinal = 2;
        let mut page = PagingBytes([0; 1024]);
        let mut p = [0u8; paging::PRIVATE_SIZE];
        for (width, fmt, constant, control, columns) in [
            (0, 0, 0, 4, 4096),
            (2, 0, 0, 0x10004, 2048),
            (4, 10, 0x44332200, 0x30004, 1024),
            (8, 0x2a, 0x33002200, 0x1130054, 512),
        ] {
            let mut input = private_allocation([2; 3]);
            input[0x6e] = width;
            input[0x28] = fmt;
            let a = registered_surface(ctx, &mut input);
            input.fill(0xee);
            let mut q = build_args(&mut page, &mut p, &mut c, 9);
            q.payload[0] = a as u64;
            q.payload[2] = 4096;
            q.payload[3] = 0x44332211;
            q.payload[4] = 0x100400000;
            let status = build_paging_callback(ctx, &mut q);
            unsafe { release_allocation_record(ctx, a) };
            assert_eq!(
                (status, page.0[6], page.0[8], page.0[17], q.multipass_offset),
                (0, constant, control, columns, 2)
            );
        }
    });
}

#[test]
fn virtual_fill_uses_allocated_span_and_distinct_raw_extent_across_retry() {
    with_adapter(|ctx| {
        ctx.access.bind();
        let mut c = context(ctx);
        c.node_ordinal = 2;
        let mut page = PagingBytes([0; 1024]);
        let mut p = [0u8; paging::PRIVATE_SIZE];
        let mut input = private_allocation([2; 3]);
        input[0x6e] = 4;
        input[0x112..0x116].copy_from_slice(&0x1800u32.to_le_bytes());
        let a = registered_surface(ctx, &mut input);
        let mut q = build_args(&mut page, &mut p, &mut c, 9);
        q.payload[0] = a as u64;
        q.payload[1] = 0x2000;
        q.payload[2] = 0x2000;
        q.payload[4] = 0x100400000;
        q.dma_size = 1024;
        let start = q.p_dma_buffer;
        assert_eq!(build_paging_callback(ctx, &mut q), 0xc01e0001u32 as i32);
        assert_eq!(
            (q.p_dma_buffer, q.multipass_offset, private_word(&p, 0x39c)),
            (start, 0, 1)
        );
        q.dma_size = 4096;
        let status = build_paging_callback(ctx, &mut q);
        unsafe { release_allocation_record(ctx, a) };
        assert_eq!(
            (
                status,
                q.multipass_offset,
                page.0[2],
                page.0[15],
                page.0[17]
            ),
            (0, 4, 0x400000, 0x1800, 0x600)
        );
    });
}

#[test]
fn virtual_fill_discard_releases_both_charge_and_active_pair_once() {
    residency_case(|ctx, q| {
        let a = q.payload[0] as Pvoid;
        q.payload[3] = 1;
        assert_eq!(build_paging_callback(ctx, q), 0);
        let start = q.p_dma_buffer;
        let active = unsafe { allocation::registration(ctx, a) }.unwrap();
        q.operation = 9;
        q.payload[1] = 0;
        q.payload[2] = 4096;
        q.payload[3] = 0;
        q.payload[4] = 0x100400000;
        q.multipass_offset = 0;
        q.dma_size = 1024;
        for _ in 0..2 {
            assert_eq!(build_paging_callback(ctx, q), 0xc01e0001u32 as i32);
            assert_eq!((q.p_dma_buffer, q.multipass_offset), (start, 0));
            assert_eq!(ctx.allocations.bytes.current, 0x5000);
        }
        q.operation = 2;
        q.multipass_offset = 19;
        for _ in 0..2 {
            assert_eq!(build_paging_callback(ctx, q), 0);
            assert_eq!(q.multipass_offset, 19);
            let r = unsafe { allocation::registration(ctx, a) }.unwrap();
            assert_eq!(
                (
                    ctx.allocations.bytes.current,
                    r.members,
                    r.segment,
                    r.address,
                    r.cached
                ),
                (0, 0, 15, [0; 2], active.cached)
            );
        }
        assert_eq!(ctx.allocations.bytes.outgoing_count, 0);
    });
}

/// KiB in use according to the escape that nvidia-smi reads.
fn reported_vram_kb(ctx: &mut WddmAdapterContext) -> u32 {
    let mut packet = [0u8; 0x54];
    for (at, value) in [
        (0, 0x4e56_4441u32),
        (4, 0x0001_0002),
        (8, 0x54),
        (0xc, 0x4e56_2a2a),
        (0x10, 0x0100_0012),
        (0x14, 1),
    ] {
        packet[at..at + 4].copy_from_slice(&value.to_le_bytes());
    }
    let mut escape: DxgkArgEscape = unsafe { core::mem::zeroed() };
    escape.private_driver_data = packet.as_mut_ptr().cast();
    escape.private_driver_data_size = packet.len() as u32;
    assert_eq!(unsafe { dxgk_ddi_escape(from_mut(ctx).cast(), &escape) }, 0);
    let word = |at: usize| u32::from_le_bytes(packet[at..at + 4].try_into().unwrap());
    word(0x34) - word(0x38)
}

/// Sends an inline RM control through `DxgkDdiEscape` and returns (NTSTATUS, escape status,
/// RM status).
fn inline_control(ctx: &mut WddmAdapterContext, cmd: u32, params: &[u8]) -> (i32, u32, u32) {
    let mut packet = [0u8; 0x60];
    let total = 0x44 + params.len();
    for (at, value) in [
        (0, 0x4e56_4441u32),
        (4, 0x0001_0002),
        (8, total as u32),
        (0xc, 0x4e56_2a2a),
        (0x10, 0x0500_002b),
        (0x14, 1),
        (0x38, cmd),
        (0x3c, params.len() as u32),
        (0x40, 0xdead_beef),
    ] {
        packet[at..at + 4].copy_from_slice(&value.to_le_bytes());
    }
    packet[0x44..total].copy_from_slice(params);
    let mut escape: DxgkArgEscape = unsafe { core::mem::zeroed() };
    escape.private_driver_data = packet.as_mut_ptr().cast();
    escape.private_driver_data_size = total as u32;
    let nt = unsafe { dxgk_ddi_escape(from_mut(ctx).cast(), &escape) };
    let word = |at: usize| u32::from_le_bytes(packet[at..at + 4].try_into().unwrap());
    (nt, word(0x2c), word(0x40))
}

/// Issue #204: stock answers 0x1B to an unelevated power limit set (MEASURED).
#[test]
fn set_controls_are_refused_for_a_caller_without_administrator_rights() {
    use crate::host::{CALLER_IS_ADMIN, SUBJECT_CAPTURES};
    use core::sync::atomic::Ordering;
    residency_case(|ctx, _| {
        let mut limit = [0u8; 12];
        limit[0] = 1;
        limit[1] = 0xfe;
        limit[4..8].copy_from_slice(&575_000u32.to_le_bytes());

        CALLER_IS_ADMIN.store(false, Ordering::SeqCst);
        let refused = inline_control(ctx, 0x2080_e61e, &limit);
        let fan = inline_control(ctx, 0x2080_c531, &limit);
        // A query of the same family group stays open to everyone.
        let query = inline_control(ctx, 0x2080_a61d, &limit);
        CALLER_IS_ADMIN.store(true, Ordering::SeqCst);
        let admin = inline_control(ctx, 0x2080_e61e, &limit);

        assert_eq!(refused, (0, 1, 0x1b));
        assert_eq!(fan, (0, 1, 0x1b));
        assert_ne!(query.2, 0x1b);
        assert_ne!(admin.2, 0x1b);
        assert_eq!(SUBJECT_CAPTURES.load(Ordering::SeqCst), 0);
    });
}

/// An impersonating thread is judged by its client token, and only from the impersonation
/// level up: an identification-level token of an administrator must not count.
#[test]
fn an_impersonating_caller_is_judged_by_its_client_token() {
    use crate::host::{CALLER_IS_ADMIN, CLIENT_IS_ADMIN, CLIENT_LEVEL_PLUS_ONE, SUBJECT_CAPTURES};
    use core::sync::atomic::Ordering;
    residency_case(|_, _| {
        let ask = |primary: bool, client: bool, level_plus_one: u32| {
            CALLER_IS_ADMIN.store(primary, Ordering::SeqCst);
            CLIENT_IS_ADMIN.store(client, Ordering::SeqCst);
            CLIENT_LEVEL_PLUS_ONE.store(level_plus_one, Ordering::SeqCst);
            let answer = crate::nt::caller_is_administrator();
            CALLER_IS_ADMIN.store(true, Ordering::SeqCst);
            CLIENT_IS_ADMIN.store(false, Ordering::SeqCst);
            CLIENT_LEVEL_PLUS_ONE.store(0u32, Ordering::SeqCst);
            answer
        };
        // No impersonation: the process token decides.
        assert!(ask(true, false, 0));
        assert!(!ask(false, true, 0));
        // Impersonating an unelevated client from an elevated process: refused.
        assert!(!ask(true, false, 3));
        assert!(!ask(true, false, 4));
        // Impersonating an administrator at impersonation or delegation level: allowed,
        // whatever the process token is.
        assert!(ask(false, true, 3));
        assert!(ask(false, true, 4));
        // An anonymous or identification-level administrator token does not count, and the
        // process token is not used in its place.
        assert!(!ask(true, true, 1));
        assert!(!ask(true, true, 2));
        assert!(!ask(false, true, 2));
        assert_eq!(SUBJECT_CAPTURES.load(Ordering::SeqCst), 0);
    });
}

/// A whole `IOCTL_NV_ADMIN_ESCAPE` buffer holding an RM control (`0x0500_0024`) or an inline
/// RM control (`0x0500_002b`) for `cmd`.
fn admin_control_buffer(eid: u32, cmd: u32) -> [u8; 0x70] {
    let mut buf = [0u8; 0x70];
    for (at, value) in [
        (8, 0x64u32),
        (0xc, 0x4e56_4441),
        (0x10, 0x0001_0002),
        (0x14, 0x64),
        (0x18, 0x4e56_2a2a),
        (0x1c, eid),
        (0x38, 0xdead_beef),
        (0x44, cmd),
        (0x4c, 0xdead_beef),
        (0x58, 0xdead_beef),
    ] {
        buf[at..at + 4].copy_from_slice(&value.to_le_bytes());
    }
    buf
}

/// Issue #204, MEASURED on the RTX 5090 with build 2598: an unelevated process could still
/// send a set control through the admin device. The gate now covers that path.
#[test]
fn the_admin_device_refuses_set_controls_of_an_unelevated_caller() {
    use crate::admin::refuse_unelevated_set;
    use crate::host::{CALLER_IS_ADMIN, SUBJECT_CAPTURES};
    use core::sync::atomic::Ordering;
    residency_case(|_, _| {
        let word = |buf: &[u8], at: usize| u32::from_le_bytes(buf[at..at + 4].try_into().unwrap());
        CALLER_IS_ADMIN.store(false, Ordering::SeqCst);
        // RM control: status word of the request at escape +0x4c.
        let mut set = admin_control_buffer(0x0500_0024, 0x2080_e61e);
        assert!(refuse_unelevated_set(&mut set));
        assert_eq!((word(&set, 0x58), word(&set, 0x38)), (0x1b, 1));
        // Inline RM control: status at escape +0x40.
        let mut inline = admin_control_buffer(0x0500_002b, 0x2080_c531);
        assert!(refuse_unelevated_set(&mut inline));
        assert_eq!((word(&inline, 0x4c), word(&inline, 0x38)), (0x1b, 1));
        // Queries stay open to everyone and the buffer is left alone.
        for cmd in [0x2080_a61d, 0x2080_a618, 0x2080_852b, 0x0000_0101] {
            let mut query = admin_control_buffer(0x0500_0024, cmd);
            let before = query;
            assert!(!refuse_unelevated_set(&mut query));
            assert_eq!(query, before);
        }
        // Another escape whose bytes happen to name a set control is not a control.
        let mut other = admin_control_buffer(0x0500_0003, 0x2080_e61e);
        assert!(!refuse_unelevated_set(&mut other));
        // A short buffer is left to the handlers.
        assert!(!refuse_unelevated_set(&mut [0u8; 0x40]));
        CALLER_IS_ADMIN.store(true, Ordering::SeqCst);
        // An administrator's set goes on to the dispatch and its range check.
        let mut admin = admin_control_buffer(0x0500_0024, 0x2080_e61e);
        let before = admin;
        assert!(!refuse_unelevated_set(&mut admin));
        assert_eq!(admin, before);
        assert_eq!(SUBJECT_CAPTURES.load(Ordering::SeqCst), 0);
    });
}

#[test]
fn virtual_transfer_moves_the_charge_and_the_reported_memory() {
    residency_case(|ctx, q| {
        q.operation = 8;
        let start = (q.p_dma_buffer, q.dma_size);
        let mut transfer = |ctx: &mut WddmAdapterContext, direction, offset, pass| {
            (q.p_dma_buffer, q.dma_size) = start;
            q.payload[1] = offset;
            q.payload[2] = 0x5000;
            q.payload[3] = 0x1_0040_0000;
            q.payload[4] = 0x1_0080_0000;
            q.payload[6] = direction;
            q.multipass_offset = pass;
            assert_eq!(build_paging_callback(ctx, q), 0);
            let bytes = ctx.allocations.bytes;
            assert_eq!(u64::from(reported_vram_kb(ctx)), bytes.current >> 10);
            (bytes.current, bytes.incoming_count, bytes.outgoing_count)
        };
        // A later part of the allocation, a later pass and a local copy do not count.
        assert_eq!(transfer(ctx, 1, 4096, 0), (0, 0, 0));
        assert_eq!(transfer(ctx, 1, 0, 1), (0, 0, 0));
        assert_eq!(transfer(ctx, 2, 0, 0), (0, 0, 0));
        // Paged in, repeated, evicted, repeated, paged in again.
        assert_eq!(transfer(ctx, 1, 0, 0), (0x5000, 1, 0));
        assert_eq!(transfer(ctx, 1, 0, 0), (0x5000, 1, 0));
        assert_eq!(transfer(ctx, 0, 0, 0), (0, 1, 1));
        assert_eq!(transfer(ctx, 0, 0, 0), (0, 1, 1));
        assert_eq!(transfer(ctx, 1, 0, 0), (0x5000, 2, 1));
    });
}

#[test]
fn virtual_fill_debit_waits_for_the_last_open_reference() {
    with_adapter(|ctx| {
        ctx.access.bind();
        let d = create_owner_device(from_mut(ctx).cast(), null_mut(), 0).unwrap();
        let a = registered_surface(ctx, &mut private_allocation([2; 3]));
        resolve_to(ctx, a, 0);
        let mut p = [[0u8; 0x24a]; 2];
        let mut items = open_items(&mut p);
        assert_eq!(try_open(d, &mut items, 0, 0), 0);
        expect_events(2, 2, 2, 2);
        let handles = items.map(|v| v.h_device_specific_allocation);
        let mut c = context(ctx);
        c.node_ordinal = 2;
        let mut page = PagingBytes([0; 1024]);
        let mut private = [0; paging::PRIVATE_SIZE];
        let mut q = build_args(&mut page, &mut private, &mut c, 9);
        q.payload[0] = a as u64;
        q.payload[2] = 4096;
        q.payload[4] = 0x100400000;
        assert_eq!(build_paging_callback(ctx, &mut q), 0);
        assert_eq!(ctx.allocations.bytes.current, 4096);
        unsafe { release_allocation_record(ctx, a) };
        assert_eq!(
            (ctx.allocations.count, ctx.allocations.bytes.current),
            (0, 4096)
        );
        try_close(d, &handles[..1]);
        assert_eq!(ctx.allocations.bytes.current, 4096);
        try_close(d, &handles[1..]);
        assert_eq!(ctx.allocations.bytes.current, 0);
        assert_eq!(unsafe { dxgk_ddi_destroy_device(d) }, 0);
        assert_eq!(crate::host::pool_balance(), 0);
    });
}

#[test]
fn manager_dispatch_rearms_the_same_event_after_short_and_rejected_requests() {
    with_adapter(|ctx| {
        ctx.access.bind();
        let mut c = context(ctx);
        c.node_ordinal = 2;
        let mut page = PagingBytes([0; 1024]);
        let mut private = [0; paging::PRIVATE_SIZE];
        let mut q = build_args(&mut page, &mut private, &mut c, 16);
        q.payload[0] = 0x400000;
        let mut identity = None;
        for (op, capacity, rc) in [
            (16, 40, 0xc01e0001u32),
            (2, 0, 0),
            (14, 4, 0),
            (0xffffffff, 8, 0),
            (16, 4096, 0),
        ] {
            q.operation = op;
            q.dma_size = capacity;
            if op == 2 {
                q.payload[0] = 0;
            } else {
                q.payload[0] = 0x400000;
            }
            crate::host::trace_begin();
            let result = build_paging_callback(ctx, &mut q);
            let events = crate::host::trace_end();
            assert_eq!(result as u32, rc);
            assert_eq!(
                events.iter().map(|e| e.0).collect::<std::vec::Vec<_>>(),
                [1, 1, 8, 2, 2]
            );
            assert!(events.iter().all(|e| e.2 == 0));
            assert_eq!(events[0].1, events[4].1);
            assert_eq!(events[1].1, events[3].1);
            assert_ne!(events[0].1, events[1].1);
            assert_eq!(*identity.get_or_insert(events[2].1), events[2].1);
        }
        crate::host::trace_begin();
        ctx.paging_events.signal(paging::completion::Event::Ready);
        let events = crate::host::trace_end();
        assert_eq!(events, [(7, identity.unwrap(), 0)]);
    });
}

#[test]
fn manager_dispatch_gates_precede_header_changes_and_waits() {
    with_adapter(|ctx| {
        let mut c = context(ctx);
        c.node_ordinal = 2;
        for (bound, phase, has_context) in [
            (false, 0, true),
            (true, 1, true),
            (true, 2, true),
            (true, 3, true),
            (true, 0, false),
        ] {
            ctx.access = Access::new(bound, phase, 0, 0);
            let mut page = PagingBytes([0; 1024]);
            let mut private = [0x55; paging::PRIVATE_SIZE];
            let mut q = build_args(&mut page, &mut private, &mut c, 16);
            q.payload[0] = 0x400000;
            if !has_context {
                q.h_system_context = null_mut();
            }
            let initial = (q.p_dma_buffer, q.dma_size);
            crate::host::trace_begin();
            let result = build_paging_callback(ctx, &mut q);
            let events = crate::host::trace_end();
            assert_eq!(result, 0);
            assert_eq!((q.p_dma_buffer, q.dma_size), initial);
            assert!(private.iter().all(|b| *b == 0x55));
            assert!(events.is_empty());
        }
    });
}

#[test]
fn manager_dispatch_counts_post_handler_space_and_skips_rearm_during_a_stop() {
    with_adapter(|ctx| {
        ctx.access.bind();
        let mut c = context(ctx);
        c.node_ordinal = 2;
        let mut page = PagingBytes([0; 1024]);
        let mut private = [0x11; paging::PRIVATE_SIZE];
        let mut q = build_args(&mut page, &mut private, &mut c, 16);
        q.payload[0] = 0x400000;
        ctx.paging_counts = paging::manager::Counts {
            calls: u32::MAX,
            with_space: u32::MAX,
        };
        for _ in 0..2 {
            ctx.paging_stops = paging::manager::Stops::new(1);
            crate::host::trace_begin();
            let result = build_paging_callback(ctx, &mut q);
            let events = crate::host::trace_end();
            assert_eq!(result as u32, 0xc01e0001);
            assert_eq!(
                events.iter().map(|e| e.0).collect::<std::vec::Vec<_>>(),
                [1, 1, 2, 2]
            );
            assert!(private.iter().all(|b| *b == 0x11));
            assert_eq!(ctx.paging_counts.calls, u32::MAX);
        }
        ctx.paging_stops = paging::manager::Stops::new(0x80000000);
        q.dma_size = 40;
        assert_eq!(build_paging_callback(ctx, &mut q) as u32, 0xc01e0001);
        assert_eq!(
            (ctx.paging_counts.calls, ctx.paging_counts.with_space),
            (0, 0)
        );
        q.operation = 2;
        q.payload[0] = 0;
        q.dma_size = 0;
        assert_eq!(build_paging_callback(ctx, &mut q), 0);
        assert_eq!(
            (ctx.paging_counts.calls, ctx.paging_counts.with_space),
            (1, 0)
        );
        q.operation = 14;
        q.dma_size = 50;
        assert_eq!(build_paging_callback(ctx, &mut q), 0);
        assert_eq!(
            (ctx.paging_counts.calls, ctx.paging_counts.with_space),
            (2, 1)
        );
    });
}

// One observed completion window contains two independently reportable
// records, including a skipped WDDM fence value. The channel is synthetic.
#[test]
fn completed_window_reports_each_record_before_cleanup() {
    with_adapter(|ctx| {
        let mut trace = InterruptTrace::default();
        set_trace(ctx, &mut trace);
        let lane = &ctx.lanes[16];
        lane.completed.store(48, Ordering::Release);
        let records = &mut ctx.tracking[16];
        for (sequence, fence) in [(1, 49), (2, 55)] {
            let t = accept_submission(lane, records, sequence, fence, 7, true);
            assert!(records.begin_issue(t, 1, 10));
            assert!(records.end_issue(t, true));
        }
        unsafe { service_deferred_submissions(ctx) };
        assert_eq!(trace.packets, [[1, 49, 2, 0, 0, 0], [1, 55, 2, 0, 0, 0]]);
        assert_eq!(ctx.tracking[16].outstanding(), 0);
        assert_eq!(ctx.lanes[16].completed.load(Ordering::Acquire), 55);
    });
}

unsafe extern "system" fn sync_post_error(
    handle: Handle,
    callback: unsafe extern "system" fn(Pvoid) -> u8,
    data: Pvoid,
    message: u32,
    returned: *mut u8,
) -> NtStatusRaw {
    let old = SpinLock::current_irql();
    crate::host::set_irql(3);
    unsafe { run_at_interrupt(handle, callback, data, message, returned) };
    crate::host::set_irql(old);
    NtStatus::UNSUCCESSFUL.raw()
}

#[test]
fn completed_records_do_not_replay_after_an_error_returned_after_the_callback() {
    with_adapter(|ctx| {
        let mut trace = InterruptTrace::default();
        set_trace(ctx, &mut trace);
        ctx.dxgk_interface.dxgk_cb_synchronize_execution = Some(sync_post_error);
        ctx.dxgk_interface.dxgk_cb_queue_dpc = Some(already_queued);
        ctx.dxgk_interface.dxgk_cb_notify_dpc = Some(dpc_notify);
        for id in [49, 55] {
            stage_completion(ctx, 16, id, true);
        }
        ctx.lanes[16].preemption.request(6);
        run_completion(ctx, 16);
        assert_eq!(
            trace.packets,
            [
                [1, 49, 2, 0, 0, 0],
                [1, 55, 2, 0, 0, 0],
                [2, 6, 55, 2, 0, 0]
            ]
        );
        assert_eq!(trace.dpcs, 2);
        assert_eq!(ctx.tracking[16].outstanding(), 0);
        assert_eq!(ctx.lanes[16].preemption.acknowledged(), 6);
        assert!(ctx.dpc.pending());
        run_completion(ctx, 16);
        invoke_dpc(ctx);
        assert_eq!(
            (trace.packets.len(), trace.dpcs, trace.delivered),
            (3, 2, 1)
        );
        assert!(!ctx.dpc.pending());
    });
}

#[test]
fn observed_command_cannot_borrow_another_channels_completion() {
    with_adapter(|ctx| {
        let mut trace = InterruptTrace::default();
        set_trace(ctx, &mut trace);
        ctx.hw_exec = unsafe { HwExecManager::alloc_uninit() };
        assert!(!ctx.hw_exec.is_null());
        let mut word = 55u64;
        let t = stage_completion(ctx, 16, 49, false);
        let hw = unsafe { &mut *ctx.hw_exec };
        let ch = &mut hw.channels[0];
        ch.in_use = true;
        ch.ready = true;
        ch.context_handle = 7;
        ch.sem_cpu_va
            .store(from_mut(&mut word) as u64, Ordering::Release);
        ch.submitted_fence.store(55, Ordering::Release);
        ch.notified_fence.store(55, Ordering::Release);
        for (handle, node, engine) in [(2, 2, 0), (1, 1, 0), (1, 2, 1)] {
            let ch = unsafe { &mut (*ctx.hw_exec).channels[0] };
            ch.chan_handle = handle;
            ch.node_ordinal = node;
            ch.engine_ordinal.store(engine, Ordering::Release);
            run_completion(ctx, 16);
            assert!(!ctx.tracking[16].record(t).unwrap().finished);
            assert!(trace.packets.is_empty());
        }
        unsafe {
            (*ctx.hw_exec).channels[0]
                .engine_ordinal
                .store(0, Ordering::Release)
        };
        trace.fail_sync = true;
        run_completion(ctx, 16);
        assert!(ctx.tracking[16].record(t).unwrap().finished);
        ctx.tracking[16].withdraw(7);
        unsafe { ExFreePoolWithTag(ctx.hw_exec.cast(), NVWIN_POOL_TAG) };
        ctx.hw_exec = null_mut();
        trace.fail_sync = false;
        run_completion(ctx, 16);
        assert_eq!(trace.packets, [[1, 49, 2, 0, 0, 0]]);
        assert_eq!(ctx.tracking[16].outstanding(), 0);
    });
}

#[test]
fn channel_lookup_rechecks_collisions_quarantine_and_slot_reuse() {
    let manager = unsafe { HwExecManager::alloc_uninit() };
    assert!(!manager.is_null());
    let hw = unsafe { &mut *manager };
    for (i, context) in [(255, 7), (35, 0x107), (36, 0x100)] {
        let ch = &mut hw.channels[i];
        ch.in_use = true;
        ch.ready = true;
        ch.context_handle = context;
        assert_eq!(hw.find_channel(context), Some(i));
    }
    assert_eq!(hw.find_channel(7), Some(255));
    hw.channels[255].ready = false;
    assert_eq!(hw.find_channel(7), None);
    hw.channels[255].ready = true;
    hw.channels[255].in_use = false;
    assert_eq!(hw.find_channel(7), None);
    hw.channels[255].in_use = true;
    hw.channels[255].context_handle = 8;
    assert_eq!(hw.find_channel(7), None);
    assert_eq!(hw.find_channel(8), Some(255));
    assert_eq!(hw.find_channel(0x107), Some(35));
    for i in [36, 35] {
        hw.channels[i].context_handle = 0;
        assert_eq!(hw.find_channel(0), Some(i));
    }
    unsafe { ExFreePoolWithTag(manager.cast(), NVWIN_POOL_TAG) };
}

#[test]
fn retirement_rechecks_each_record_and_refreshes_channels_between_passes() {
    with_adapter(|ctx| {
        ctx.hw_exec = unsafe { HwExecManager::alloc_uninit() };
        assert!(!ctx.hw_exec.is_null());
        let mut sem = 0u64;
        for (slot, context, handle) in [(35, 7, 1), (36, 9, 2)] {
            let ch = unsafe { &mut (*ctx.hw_exec).channels[slot] };
            ch.in_use = true;
            ch.ready = true;
            ch.context_handle = context;
            ch.chan_handle = handle;
            ch.sem_cpu_va
                .store(from_mut(&mut sem) as u64, Ordering::Release);
            ch.notified_fence.store(0, Ordering::Release);
        }
        let records = &mut ctx.tracking[0];
        for (i, (context, handle, fence)) in [
            (7, 1, u32::MAX),
            (7, 2, 0),
            (8, 1, 0),
            (8, 1, 0),
            (9, 2, 0),
            (7, 1, 0),
            (9, 2, 1),
        ]
        .into_iter()
        .enumerate()
        {
            let t = accept_submission(&ctx.lanes[0], records, i as u32 + 1, fence, context, true);
            assert!(records.begin_issue(t, handle, 10));
            assert!(records.end_issue(t, false));
        }
        // No synchronization callback: examine the observations before publication.
        run_completion(ctx, 0);
        let finished = |ctx: &mut WddmAdapterContext| {
            core::array::from_fn(|i| ctx.tracking[0].record(i as u32).unwrap().finished)
        };
        assert_eq!(
            finished(ctx),
            [true, false, false, false, true, true, false]
        );
        unsafe { (*ctx.hw_exec).channels[35].context_handle = 8 };
        run_completion(ctx, 0);
        assert_eq!(finished(ctx), [true, false, true, true, true, true, false]);
        unsafe { ExFreePoolWithTag(ctx.hw_exec.cast(), NVWIN_POOL_TAG) };
        ctx.hw_exec = null_mut();
    });
}

#[test]
fn completion_window_bounds_sync_work_and_does_not_skip_records() {
    with_adapter(|ctx| {
        let mut trace = InterruptTrace::default();
        set_trace(ctx, &mut trace);
        for id in 1..=65 {
            stage_completion(ctx, 1, id * 3, true);
        }
        for (total, remaining) in [(32, 33), (64, 1), (65, 0)] {
            run_completion(ctx, 1);
            assert_eq!(trace.packets.len(), total);
            assert_eq!(ctx.tracking[1].outstanding(), remaining);
            assert_eq!(ctx.lanes[1].tracked.load(Ordering::Acquire), remaining != 0);
        }
        assert_eq!(trace.dpcs, 3);
        for (i, v) in trace.packets.iter().enumerate() {
            assert_eq!(*v, [1, (i as u32 + 1) * 3, 0, 1, 0, 0]);
        }
    });
}

#[test]
fn local_physical_update_keeps_data_out_of_gp_and_resumes_after_short_copy() {
    with_adapter(|ctx| {
        ctx.access.bind();
        ctx.preemption_caps.update_architecture(0x1b0, 2);
        let mut owner = 0usize;
        let token = from_mut(&mut owner) as usize;
        let pending = ctx
            .wddm_state
            .prepare_process(ArchFamily::Blackwell2, token, 7, 0)
            .unwrap();
        let _ = ctx.wddm_state.finish_process(pending, 7, true);
        let mut c = context(ctx);
        c.node_ordinal = 2;
        c.policy.class = 0;
        c.factory = nv_win_core::wddm_state::context::Factory::Virtual;
        let entries: [DxgkPte; 16] = core::array::from_fn(|i| DxgkPte {
            flags: 65,
            page_address: 0x1234 + i as u64,
        });
        let mut page = PagingBytes([0; 1024]);
        let mut private = [0u8; paging::PRIVATE_SIZE];
        let mut progress = 0;
        for (capacity, n, more, sequence) in
            [(2056, 0, true, 0), (2064, 2, true, 1), (4096, 14, false, 2)]
        {
            page.0.fill(0x5a5a5a5a);
            private.fill(0x55);
            let mut q = build_args(&mut page, &mut private, &mut c, 11);
            q.dma_size = capacity;
            q.multipass_offset = progress;
            let u = unsafe {
                &mut *q
                    .payload
                    .as_mut_ptr()
                    .cast::<DxgkBuildPagingUpdatePageTable>()
            };
            u.update_mode = 2;
            u.h_process = token as Pvoid;
            u.page_table_address_lo = 2;
            u.page_table_address_hi = 0x10000;
            u.start_index = 4;
            u.num_page_table_entries = 16;
            u.p_page_table_entries = entries.as_ptr();
            u.first_pte_virtual_address = 0x8000000;
            let before = q.p_dma_buffer as usize;
            let result = build_paging_callback(ctx, &mut q) as u32;
            assert_eq!(result, if more { 0xc01e_0001 } else { 0 });
            let bytes = if n == 0 { 0 } else { n * 8 + 64 };
            assert_eq!(q.p_dma_buffer as usize - before, bytes as usize);
            assert_eq!(q.dma_size, capacity - bytes);
            assert_eq!(q.multipass_offset, progress + n);
            assert_eq!(private_word(&private, 4), bytes);
            assert_eq!(private_word(&private, 0xf0), u32::from(n > 0));
            assert_eq!(private_word(&private, 0x39c), sequence.max(1));
            assert_eq!(ctx.paging_batches.progress.issued[0], sequence);
            assert_eq!(page.0[bytes as usize / 4], 0x5a5a5a5a);
            if n != 0 {
                let method = (n * 2) as usize;
                for i in 0..n {
                    assert_eq!(
                        page.0[2 * i as usize],
                        ((0x1234 + progress + i) << 12) | 0x601
                    );
                    assert_eq!(page.0[2 * i as usize + 1], 0);
                }
                assert_eq!(
                    &page.0[method..method + 16],
                    &[
                        0x20028098,
                        0,
                        0,
                        0x20068102,
                        0,
                        0x10000 + (4 + progress) * 8,
                        0xfffff000,
                        0xfffff000,
                        n * 8,
                        1,
                        0x20018101,
                        0x400000,
                        0x20018100,
                        0,
                        0x200180c0,
                        0x2186
                    ]
                );
                let id = paging::Identity {
                    context: q.h_system_context as usize,
                    private: q.p_dma_buffer_private_data as usize,
                    base: 0x400000,
                };
                let mut gp = [0; paging::DESCRIPTORS];
                let (count, snapshot) = ctx
                    .paging_batches
                    .take_snapshot(id, bytes, 0, &mut gp)
                    .unwrap();
                assert_eq!((count, snapshot.sequence), (1, sequence));
                assert_eq!(gp[0], (64 << 40) | (0x400000 + u64::from(n * 8)));
            }
            progress = q.multipass_offset;
        }
        assert_eq!(progress, 16);
        let _ = ctx.wddm_state.release_process(token).unwrap();
    });
}

#[test]
fn unsupported_physical_table_owners_and_ranges_never_publish_a_descriptor() {
    with_adapter(|ctx| {
        ctx.access.bind();
        ctx.preemption_caps.update_architecture(0x1b0, 2);
        let mut c = context(ctx);
        let mut page = PagingBytes([0x55555555; 1024]);
        let mut private = [0xa5; paging::PRIVATE_SIZE];
        let entries = [DxgkPte {
            flags: 65,
            page_address: 0x1234,
        }; 2];
        for (level, first, base, owner, expected) in [
            (3, 0, 0, 0, NtStatus::NOT_SUPPORTED),
            (1, 0, 0, 0, NtStatus::NOT_SUPPORTED),
            (0, 0, 0, 1, NtStatus::NOT_SUPPORTED),
            (0, 511, 0, 0, NtStatus::INVALID_PARAMETER),
            (0, 0, u64::MAX - 7, 0, NtStatus::INVALID_PARAMETER),
        ] {
            let mut q = build_args(&mut page, &mut private, &mut c, 11);
            let u = unsafe {
                &mut *q
                    .payload
                    .as_mut_ptr()
                    .cast::<DxgkBuildPagingUpdatePageTable>()
            };
            u.update_mode = 2;
            u.page_table_level = level;
            u.page_table_address_lo = 2;
            u.page_table_address_hi = base;
            u.start_index = first;
            u.h_allocation = owner as Pvoid;
            u.num_page_table_entries = 2;
            u.p_page_table_entries = entries.as_ptr();
            assert_eq!(build_paging_callback(ctx, &mut q), expected.raw());
            assert_eq!(q.multipass_offset, 0);
            assert_eq!(q.dma_size, 4096);
            assert_eq!(private, [0xa5; paging::PRIVATE_SIZE]);
            assert_eq!(page.0, [0x55555555; 1024]);
        }
    });
}

// Synthetic external bindings. The paging channel is on a separate
// device. Its own PDB and tracking header must never become the target.
fn paging_owners(ctx: &mut WddmAdapterContext, token: usize) -> (WddmContextWrapper, u32) {
    use nv_win_core::wddm_state::directory::Installed;
    let system = Installed::coherent(0x40000, 3, 0x280000, 0x280806, 0x8755400000).unwrap();
    paging_owners_with_system(ctx, token, 0x40000, system)
}

fn paging_owners_with_system(
    ctx: &mut WddmAdapterContext,
    token: usize,
    root: u64,
    system: nv_win_core::wddm_state::directory::Installed,
) -> (WddmContextWrapper, u32) {
    use nv_win_core::wddm_state::directory::Installed;
    ctx.access.bind();
    ctx.preemption_caps.update_architecture(0x1b0, 2);
    let mut c = context(ctx);
    let state = &mut ctx.wddm_state;
    let p = state
        .prepare_process(ArchFamily::Blackwell2, token, 7, 0)
        .unwrap();
    let _ = state.finish_process(p, 7, true);
    let owner = state.process_owner(token).unwrap();
    let device = state.create_device_for_process(0, owner).unwrap();
    let target = state.create_context(device, 0, 1).unwrap();
    state
        .publish_context_root(target, 0x20000, 0x30004)
        .unwrap();
    let paging_device = state.create_device(0).unwrap();
    let sys = state
        .create_context(paging_device, nv_win_core::wddm_state::PAGING_NODE, 1)
        .unwrap();
    state.publish_context_root(sys, root, 0x50004).unwrap();
    assert!(state.publish_system_context(sys));
    assert!(state.publish_installed(sys, system));
    assert!(state.publish_installed(
        target,
        Installed::coherent(0x20000, 17, 0x1234567000, 0x1234567806, 0x510000).unwrap()
    ));
    c.handle = sys;
    c.device = paging_device as usize;
    c.node_ordinal = nv_win_core::wddm_state::PAGING_NODE;
    c.policy.class = 0;
    (c, target)
}

// Continue the GSP fixture through the actual BuildPagingBuffer callback.
// This passes only the copyable readback across the large-stack boundary.
impl HwExecManager {
    pub(crate) fn check_copy_flush(&self, index: usize) {
        let channel = &self.channels[index];
        let system = self.installed_directory(index).unwrap();
        let slot = channel.vaspace_idx;
        let root = self.vaspaces[slot].root_pd2_pa;
        let target = channel.fence_pb_va + 0x60;
        with_adapter(move |ctx| {
            let mut owner = 0usize;
            let token = from_mut(&mut owner) as usize;
            let (mut c, _) = paging_owners_with_system(ctx, token, root, system);
            let mut page = PagingBytes([0xcccccccc; 1024]);
            let mut private = [0xa5; paging::PRIVATE_SIZE];
            let mut q = build_args(&mut page, &mut private, &mut c, 12);
            q.payload[2] = token as u64;
            let (hi, lo) = ((target >> 32) as u32, target as u32);
            for next in 0..2 {
                q.p_dma_buffer = page.0.as_mut_ptr().cast();
                q.dma_size = 164;
                assert_eq!(build_paging_callback(ctx, &mut q), 0);
                assert_eq!(page.0[1..4], [hi, lo, next]);
                assert_eq!(page.0[7..10], [lo, hi, next]);
                assert_eq!(page.0[13..17], [0, 0, 0x34567aa0, 0x48000012]);
                assert_eq!(ctx.paging_batches.directories(), (1 << 17) | (1 << slot));
                assert!(ctx.wddm_state.publish_installed(c.handle, system));
            }
            ctx.paging_batches
                .discard_context(q.h_system_context as usize);
            assert_eq!(ctx.paging_batches.directories(), 0);
            ctx.wddm_state.release_process(token).unwrap();
        });
    }
}

#[test]
fn process_flush_orders_the_table_copy_and_fill_through_virtual_submission() {
    use nv_win_core::wddm_state::context::Factory;
    for factory in [Factory::Ordinary, Factory::Virtual] {
        for physical in [false, true] {
            with_adapter(move |ctx| {
                let mut token_object = 0usize;
                let token = from_mut(&mut token_object) as usize;
                let (mut c, target) = paging_owners(ctx, token);
                c.factory = factory;
                let mut dma = PagingBytes([0x5a5a5a5a; 1024]);
                let mut private = [0xa5; paging::PRIVATE_SIZE];
                let mut ap = private_allocation([2; 3]);
                ap[0x6e] = 1;
                let h = registered_surface(ctx, &mut ap);
                let mut pt = [0u64; 512];
                let source = [DxgkPte {
                    flags: 65,
                    page_address: 0x1234,
                }; 16];
                let copy = if physical { 192 } else { 0 };
                let mut offset = 0;
                for (op, bytes, progress) in [(11, copy, 16), (12, 88, 0), (9, 84, 2)] {
                    let mut q = build_args(&mut dma, &mut private, &mut c, op);
                    q.p_dma_buffer = unsafe { dma.0.as_mut_ptr().cast::<u8>().add(offset).cast() };
                    q.dma_buffer_write_offset = offset as u32;
                    q.dma_size = 4096 - q.dma_buffer_write_offset;
                    let capacity = q.dma_size;
                    if op == 11 {
                        let u = unsafe {
                            &mut *q
                                .payload
                                .as_mut_ptr()
                                .cast::<DxgkBuildPagingUpdatePageTable>()
                        };
                        u.page_table_address_lo = if physical { 2 } else { pt.as_mut_ptr() as u64 };
                        u.page_table_address_hi = 0x10000;
                        u.update_mode = if physical { 2 } else { 0 };
                        u.h_process = token as Pvoid;
                        u.num_page_table_entries = 16;
                        u.first_pte_virtual_address = 0x100400000;
                        u.p_page_table_entries = source.as_ptr();
                    } else if op == 12 {
                        q.payload[1] = 0x20000; // Windows PD2
                        q.payload[2] = token as u64;
                        q.payload[3] = 0x100400000;
                        q.payload[4] = 0x100410000;
                    } else {
                        q.payload[0] = h as u64;
                        q.payload[2] = 4096;
                        q.payload[4] = 0x100400000;
                    }
                    let old = q.p_dma_buffer as usize;
                    assert_eq!(build_paging_callback(ctx, &mut q), 0);
                    assert_eq!(q.p_dma_buffer as usize - old, bytes);
                    assert_eq!(q.multipass_offset, progress);
                    assert_eq!(
                        q.dma_size,
                        capacity
                            - if factory == Factory::Virtual {
                                bytes as u32
                            } else {
                                0
                            }
                    );
                    offset += bytes;
                }
                let start = copy / 4;
                // 141995CC0, 140E1F120 and 141996E70. Independent
                // constructor token zero, fourth row, aperture two.
                assert_eq!(
                    dma.0[start..start + 22],
                    [
                        0x20038090, 0x87, 0x55400060, 0, 0x200180c0, 0xc, 0x20058017, 0x55400060,
                        0x87, 0, 0, 0, 0x2004800a, 0x400004, 1, 0x34567aa0, 0x48000012, 0x2004800a,
                        0, 0, 0, 0x80000000
                    ]
                );
                assert_eq!(dma.0[start + 22], 0x20048100);
                assert_eq!(dma.0[offset / 4], 0x5a5a5a5a);
                let mask = (1 << 17) | (1 << 3);
                assert_eq!(ctx.paging_batches.directories(), mask);
                ctx.wddm_state.withdraw_context_root(target);
                // No new request can select this target. The existing
                // one must survive through both partial submissions.
                assert!(ctx
                    .wddm_state
                    .channel_flush(c.handle, token, 0, 0)
                    .is_none());
                ctx.hw_exec = unsafe { HwExecManager::alloc_uninit() };
                assert!(!ctx.hw_exec.is_null());
                let mut s: DxgkArgSubmitCommandVirtual = unsafe { core::mem::zeroed() };
                s.h_context = from_mut(&mut c).cast();
                s.dma_buffer_private_data = private.as_mut_ptr().cast();
                s.flags = 1;
                s.node_ordinal = c.node_ordinal;
                s.submission_fence_id = 49;
                s.dma_buffer_virtual_address = 0x400000;
                s.dma_buffer_size = copy as u32 + 88;
                assert_eq!(
                    unsafe { dxgk_ddi_submit_command_virtual(from_mut(ctx).cast(), &s) },
                    0
                );
                assert_eq!(ctx.paging_batches.directories(), mask);
                let n = usize::from(physical);
                assert_eq!(ctx.d3d_q[0].pre_n as usize, n + 1);
                if physical {
                    assert_eq!(ctx.d3d_q[0].pre_gp[0], 0x400000400080);
                }
                assert_eq!(ctx.d3d_q[0].pre_gp[n], 0x580000400000 + copy as u64);
                s.dma_buffer_virtual_address += u64::from(s.dma_buffer_size);
                s.dma_buffer_size = 84;
                s.submission_fence_id = 50;
                assert_eq!(
                    unsafe { dxgk_ddi_submit_command_virtual(from_mut(ctx).cast(), &s) },
                    0
                );
                assert_eq!(ctx.d3d_q[1].pre_n, 1);
                assert_eq!(ctx.d3d_q[1].pre_gp[0], 0x540000400058 + copy as u64);
                assert_eq!(ctx.paging_batches.directories(), 0);
                assert_eq!(
                    retained_directories(&ctx.paging_batches, &ctx.tracking),
                    mask
                );
                let lane = gp_lane(c.node_ordinal, 0).unwrap();
                assert_eq!(ctx.tracking[lane].directories(), mask);
                assert_eq!(ctx.tracking[lane].outstanding(), 2);
                // No hardware in the fixture. Abandon the unissued queue.
                ctx.tracking[lane].discard();
                assert_eq!(retained_directories(&ctx.paging_batches, &ctx.tracking), 0);
                assert_eq!(ctx.lanes[lane].completed.load(Ordering::Acquire), 0);
                unsafe {
                    release_allocation_record(ctx, h);
                    ExFreePoolWithTag(ctx.hw_exec.cast(), NVWIN_POOL_TAG)
                };
                ctx.hw_exec = null_mut();
            });
        }
    }
}

#[test]
fn flush_only_spends_a_token_after_admission_and_keeps_it_on_rebind() {
    use nv_win_core::wddm_state::directory::Installed;
    with_adapter(|ctx| {
        let mut owner = 0usize;
        let token = from_mut(&mut owner) as usize;
        let (mut c, _) = paging_owners(ctx, token);
        let mut page = PagingBytes([0xcccccccc; 1024]);
        let mut private = [0xa5; paging::PRIVATE_SIZE];
        let mut q = build_args(&mut page, &mut private, &mut c, 12);
        // REA 1032 (141996e8c..ef8): missing target PDB falls back to global
        // invalidate ([0, 0, 0x2a1, 0x48000000]) instead of INVALID_PARAMETER,
        // while insufficient DMA (< 164 B) still returns 0xC01E0001 without
        // spending a tracking token.
        q.payload[2] = token as u64;
        q.dma_size = 160;
        assert_eq!(build_paging_callback(ctx, &mut q), 0xc01e0001u32 as i32);
        assert_eq!(private_word(&private, 0xf0), 0);
        assert_eq!(ctx.paging_batches.directories(), 0);
        assert_eq!(page.0[0], 0xcccccccc);
        q.dma_size = 164;
        for next in 0..2 {
            q.p_dma_buffer = page.0.as_mut_ptr().cast();
            assert_eq!(build_paging_callback(ctx, &mut q), 0);
            assert_eq!(page.0[3], next);
            assert_eq!(page.0[9], next);
            // Both range endpoints zero. This is a process flush.
            assert_eq!(page.0[13..17], [0, 0, 0x34567aa0, 0x48000012]);
            assert!(ctx.wddm_state.publish_installed(
                c.handle,
                Installed::coherent(0x40000, 3, 0x280000, 0x280806, 0x8755400000).unwrap()
            ));
        }
        assert_ne!(ctx.paging_batches.directories(), 0);
        ctx.paging_batches
            .discard_context(q.h_system_context as usize);
        assert_eq!(ctx.paging_batches.directories(), 0);
        ctx.wddm_state.release_process(token).unwrap();
        q.p_dma_buffer = page.0.as_mut_ptr().cast();
        assert_eq!(build_paging_callback(ctx, &mut q), 0);
        // Released process has no PDB -> global invalidate referencing only the paging slot (3).
        assert_eq!(page.0[13..17], [0, 0, 0x0000_02a1, 0x4800_0000]);
        assert_eq!(ctx.paging_batches.directories(), 1 << 3);
    });
}

#[test]
fn installed_directory_requires_coherent_readback_and_successful_release() {
    use crate::dma::{DmaAllocation, DEFAULT_DMA_MAX_PHYS};
    use nv_win_core::mmu::Aperture;
    use nv_win_core::wddm_state::directory::Installed;
    let baseline = crate::host::pool_balance();
    let ptr = unsafe { HwExecManager::alloc_uninit() };
    assert!(!ptr.is_null());
    let hw = unsafe { &mut *ptr };
    let mut bar = MappedBar0::unmapped();
    let slot = 63;
    let page = || unsafe { DmaAllocation::alloc_coherent(4096, DEFAULT_DMA_MAX_PHYS) }.unwrap();
    let pd4 = page();
    let pa = pd4.phys_addr();
    let pd2 = pa + 0x2000;
    let tracking = crate::hw_exec::KMD_VA_BASE;
    let va = &mut hw.vaspaces[slot];
    va.in_use = true;
    va.pd_bound = true;
    va.root_ap = Aperture::SystemCoherent;
    va.root_pd2_pa = pd2;
    va.record_directory(123, 234, 5);
    va.pd4_dma = Some(pd4);
    let channel = &mut hw.channels[0];
    channel.in_use = true;
    channel.ready = true;
    channel.vaspace_idx = slot;
    channel.work_submit_token = 17;
    channel.fence_pb_va = tracking;
    channel.fence_pb_dma = Some(page());
    channel.instance_dma = Some(page());
    let ramin = unsafe {
        channel
            .instance_dma
            .as_mut()
            .unwrap()
            .as_mut_ptr()
            .add(0x200)
            .cast::<u64>()
    };
    hw.test_ordinary(0, 123, 234);
    for wrong in [0, pa, pa | 0x805, pa | 0x807, pd2 | 0x806] {
        unsafe { core::ptr::write_volatile(ramin, wrong) };
        assert_eq!(hw.installed_directory(0), None);
    }
    unsafe { core::ptr::write_volatile(ramin, pa | 0x806) };
    let expected = Installed::coherent(pd2, slot, pa, pa | 0x806, tracking).unwrap();
    assert_eq!(hw.installed_directory(0), Some(expected));
    hw.channels[0].ready = false;
    assert_eq!(hw.installed_directory(0), None);
    hw.reclaim_directory(slot, 0, None, &mut bar);
    assert_eq!(hw.vaspaces[slot].root_pd2_pa, pd2);
    hw.channels[0].in_use = false;
    hw.channels[0].fence_pb_dma.take();
    hw.channels[0].instance_dma.take();
    // With no RM service the old key must be detached, but owned storage
    // cannot be freed until the handle and queued references are gone.
    hw.reclaim_directory(slot, 0, None, &mut bar);
    assert_eq!(hw.vaspaces[slot].root_pd2_pa, 0);
    assert_eq!(hw.vaspaces[slot].gsp_vaspace_handle, 5);
    assert!(hw.vaspaces[slot].pd4_dma.is_some());
    hw.vaspaces[slot].gsp_vaspace_handle = 0;
    hw.reclaim_directory(slot, 1 << slot, None, &mut bar);
    assert!(hw.vaspaces[slot].in_use && hw.vaspaces[slot].pd4_dma.is_some());
    hw.reclaim_directory(slot, 0, None, &mut bar);
    assert!(!hw.vaspaces[slot].in_use && hw.vaspaces[slot].pd4_dma.is_none());
    unsafe { ExFreePoolWithTag(ptr.cast(), NVWIN_POOL_TAG) };
    assert_eq!(crate::host::pool_balance(), baseline);
}

#[path = "primary.rs"]
mod primary;

#[path = "startup.rs"]
mod startup;

// 14187E97C..E9AC diagnoses an absent context without dispatching it.
#[test]
fn destroy_context_without_a_handle_is_a_noop() {
    let before = crate::host::pool_balance();
    assert_eq!(unsafe { dxgk_ddi_destroy_context(null_mut()) }, 0);
    assert_eq!(crate::host::pool_balance(), before);
}

#[test]
fn calibration_uses_the_inclusive_bound_and_preserves_flags() {
    use nv_win_abi::wddm::PciResourceBar;
    use nv_win_core::{gpu::MmioAccess, wddm_state::SCHEDULER_NODES};
    with_adapter(|ctx| {
        let sample = |ctx: &mut WddmAdapterContext, node: u32, tick: u64, gpu: u64, hz: u64| {
            crate::host::set_ticks(tick as i64);
            let mut data = [0xa5u8; 40];
            let st = unsafe {
                dxgk_ddi_calibrate_gpu_clock(
                    from_mut(ctx).cast(),
                    node,
                    0,
                    data.as_mut_ptr().cast(),
                )
            };
            assert_eq!(st, NtStatus::SUCCESS.raw());
            assert_eq!(&data[24..], &[0xa5; 16]);
            assert_eq!(&data[..8], &hz.to_le_bytes());
            assert_eq!(&data[8..16], &gpu.to_le_bytes());
            assert_eq!(&data[16..24], &tick.to_le_bytes());
            assert_eq!(unsafe { crate::nt::KeGetCurrentIrql() }, 2);
        };
        let hz = 1_000_000_000;
        let bar = PciResourceBar {
            physical_address: 0x10000,
            size: 0x10000,
            ..Default::default()
        };
        ctx.bar0_map = unsafe { MappedBar0::map(bar) }.unwrap();
        ctx.bar0_map.write32(0x9410, 1);
        ctx.bar0_map.write32(0x9400, 7);
        crate::host::set_irql(2);
        sample(ctx, SCHEDULER_NODES, 101, 0x100000007, hz);
        ctx.bar0_map.write32(0x9400, 8);
        sample(ctx, SCHEDULER_NODES + 1, 102, 0x100000007, hz);
        ctx.emulator = true;
        let mut data = [0xa5u8; 32];
        assert_eq!(
            unsafe {
                dxgk_ddi_calibrate_gpu_clock(from_mut(ctx).cast(), 0, 0, data.as_mut_ptr().cast())
            },
            NtStatus::INVALID_PARAMETER.raw()
        );
        assert_eq!(data, [0xa5; 32]);
        ctx.emulator_clock = true;
        sample(ctx, 0, 103, 0x100000008, hz);
        crate::host::set_irql(0);
        unsafe { ctx.bar0_map.unmap() };
        crate::host::set_irql(2);
        sample(ctx, 0, 104, 0x100000008, hz);
        crate::host::set_irql(0);
    });
}

/// A failed FlushTlb is bugcheck 0x10E (0xB) in dxgmms2. The callback must pass
/// with the capability bits StartDevice derives from the probed card, on every
/// Blackwell2 chip with a product row. The first row is the RTX 5070 Ti that stopped.
#[test]
fn flush_tlb_accepts_the_probed_caps_of_every_blackwell2_chip() {
    for (boot0, boot42, device) in [
        (0x1b30_00a1u32, 0x1b3a_1000u32, 0x2c05u32), // GB203
        (0x1b20_00a1, 0x1b2a_1000, 0x2b85),          // GB202
        (0x1b50_00a1, 0x1b5a_1000, 0x2f04),          // GB205
        (0x1b60_00a1, 0x1b6a_1000, 0x2d04),          // GB206
    ] {
        with_adapter(move |ctx| {
            let mut owner = 0usize;
            let token = from_mut(&mut owner) as usize;
            let (mut c, _) = paging_owners(ctx, token);
            let bar = nv_win_abi::wddm::PciResourceBar {
                physical_address: 0x10000,
                size: 0x10000,
                ..Default::default()
            };
            let mut mmio = unsafe { MappedBar0::map(bar) }.unwrap();
            mmio.write32(0, boot0);
            mmio.write32(0xa00, boot42);
            let mut pci = [0; 256];
            pci[..4].copy_from_slice(&(device << 16 | 0x10de).to_le_bytes());
            let identity = ctx
                .adapter
                .start_with_pci(
                    bar,
                    Default::default(),
                    Default::default(),
                    &mmio,
                    Some(&pci),
                )
                .unwrap();
            unsafe { mmio.unmap() };
            assert_eq!(identity.boot_id.chip_id, boot42 >> 20);
            ctx.preemption_caps = nv_win_core::rmapi::native_preemption_for_model(
                identity,
                ctx.preemption_settings,
                ctx.model.adapter(),
            );
            let mut page = PagingBytes([0xcccccccc; 1024]);
            let mut private = [0xa5; paging::PRIVATE_SIZE];
            let mut q = build_args(&mut page, &mut private, &mut c, 12);
            q.payload[2] = token as u64;
            q.dma_size = 164;
            assert_eq!(build_paging_callback(ctx, &mut q), 0, "{device:#x}");
            // The target process PDB, invalidated on the paging channel.
            assert_eq!(page.0[13..17], [0, 0, 0x34567aa0, 0x48000012]);
        });
    }
}

#[test]
fn flush_tlb_falls_back_to_global_invalidate_and_handles_unbound_system_root() {
    with_adapter(|ctx| {
        let mut owner = 0usize;
        let token = from_mut(&mut owner) as usize;
        let (mut c, _) = paging_owners(ctx, token);
        let mut page = PagingBytes([0xcccccccc; 1024]);
        let mut private = [0xa5; paging::PRIVATE_SIZE];

        // 1. Unbound target process (token = 0 or unknown) falls back to 621.01
        //    global invalidate ([0, 0, 0x2a1, 0x4800_0000]) per REA 1032.
        let mut q = build_args(&mut page, &mut private, &mut c, 12);
        q.payload[2] = 0;
        q.dma_size = 164;
        assert_eq!(build_paging_callback(ctx, &mut q), 0);
        assert_eq!(page.0[13..17], [0, 0, 0x0000_02a1, 0x4800_0000]);

        // 2. When the system paging context itself has no installed directory yet,
        //    FlushTlb returns STATUS_SUCCESS (0 bytes) instead of INVALID_PARAMETER
        //    so dxgmms2!VIDMM_GLOBAL::FlushGpuVaTlb does not BugCheck 0x10E (0xB).
        ctx.wddm_state.withdraw_context_root(c.handle);
        let mut page2 = PagingBytes([0xdddddddd; 1024]);
        let mut private2 = [0x5a; paging::PRIVATE_SIZE];
        let mut q2 = build_args(&mut page2, &mut private2, &mut c, 12);
        q2.payload[2] = token as u64;
        q2.dma_size = 164;
        let before = q2.p_dma_buffer;
        assert_eq!(build_paging_callback(ctx, &mut q2), 0);
        assert_eq!(q2.p_dma_buffer, before);
        assert_eq!(page2.0[0], 0xdddddddd);
    });
}

#[test]
fn wrapped_zero_sibling_fence_blocks_reset_and_completion_scan() {
    with_adapter(|ctx| {
        ctx.adapter.lifecycle = nv_win_core::gpu::AdapterLifecycle::Started;
        ctx.access.bind();
        ctx.hw_exec = unsafe { HwExecManager::alloc_uninit() };
        assert!(!ctx.hw_exec.is_null());
        let mut primary_sem = 0u64;
        let mut sibling_sem = u64::from(u32::MAX);
        let ch = unsafe { &mut (*ctx.hw_exec).channels[0] };
        ch.in_use = true;
        ch.ready = true;
        ch.sem_cpu_va
            .store(from_mut(&mut primary_sem) as u64, Ordering::Release);
        ch.submitted_fence.store(0, Ordering::Release);
        ch.notified_fence.store(u32::MAX, Ordering::Release);
        let sibling = &mut ch.siblings[1];
        sibling.ready = true;
        sibling
            .sem_cpu_va
            .store(from_mut(&mut sibling_sem) as u64, Ordering::Release);
        sibling.submitted_fence.store(0, Ordering::Release);
        // Primary finished wrapped fence 0, but sibling is still at u32::MAX.
        assert!(unsafe { scan_channel_fences(from_mut(ctx)) });
        assert_eq!(ch.notified_fence.load(Ordering::Acquire), Some(u32::MAX));
        // Even if primary were caught up, pending wrapped fence 0 on sibling blocks reset.
        ch.notified_fence.store(0, Ordering::Release);
        assert_eq!(
            unsafe { dxgk_ddi_reset_from_timeout(from_mut(ctx).cast()) },
            NtStatus::UNSUCCESSFUL.raw()
        );
        // Once sibling catches up to 0, reset can proceed and scan clears the sibling.
        ch.notified_fence.store(u32::MAX, Ordering::Release);
        unsafe { core::ptr::write_volatile(&mut sibling_sem, 0) };
        assert!(unsafe { scan_channel_fences(from_mut(ctx)) });
        assert_eq!(ch.notified_fence.load(Ordering::Acquire), Some(0));
        assert_eq!(ch.siblings[1].submitted_fence.load(Ordering::Acquire), None);
        assert_eq!(
            unsafe { dxgk_ddi_reset_from_timeout(from_mut(ctx).cast()) },
            0
        );
        unsafe { ExFreePoolWithTag(ctx.hw_exec.cast(), NVWIN_POOL_TAG) };
        ctx.hw_exec = null_mut();
    });
}

#[test]
fn fresh_channel_first_fence_zero_and_sibling_arm_seed_baseline() {
    with_adapter(|ctx| {
        ctx.adapter.lifecycle = nv_win_core::gpu::AdapterLifecycle::Started;
        ctx.access.bind();
        let mut trace = InterruptTrace::default();
        set_trace(ctx, &mut trace);
        ctx.hw_exec = unsafe { HwExecManager::alloc_uninit() };
        assert!(!ctx.hw_exec.is_null());
        let mut primary_sem = 0u64;
        let mut sibling_sem = 0u64;
        let hw = unsafe { &mut *ctx.hw_exec };
        let ch = &mut hw.channels[0];
        ch.node_ordinal = 0;
        ch.chan_handle = 1;
        ch.context_handle = 7;
        ch.in_use = true;
        ch.ready = true;
        ch.sem_cpu_va
            .store(from_mut(&mut primary_sem) as u64, Ordering::Release);
        ch.siblings[1].ready = true;
        ch.siblings[1]
            .sem_cpu_va
            .store(from_mut(&mut sibling_sem) as u64, Ordering::Release);
        // Prepare first submission with wrapped fence 0 on both primary and sibling.
        ch.prepare_fence(0);
        ch.siblings[1].arm_fence(0);
        assert_eq!(primary_sem as u32, u32::MAX);
        assert_eq!(sibling_sem as u32, u32::MAX);
        assert_eq!(ch.notified_fence.load(Ordering::Acquire), None);
        ch.submitted_fence.store(0, Ordering::Release);
        let ticket = accept_submission(&ctx.lanes[0], &mut ctx.tracking[0], 1, 0, 7, true);
        assert!(ctx.tracking[0].begin_issue(ticket, 1, 10));
        assert!(ctx.tracking[0].end_issue(ticket, false));
        // Before GPU writes 0, scan does not advance and reset is blocked.
        assert!(unsafe { scan_channel_fences(from_mut(ctx)) });
        assert_eq!(ch.notified_fence.load(Ordering::Acquire), None);
        run_completion(ctx, 0);
        assert_eq!(ctx.tracking[0].outstanding(), 1);
        assert_eq!(
            unsafe { dxgk_ddi_reset_from_timeout(from_mut(ctx).cast()) },
            NtStatus::UNSUCCESSFUL.raw()
        );
        // Primary completes 0 while sibling is still at u32::MAX: still held.
        unsafe { core::ptr::write_volatile(&mut primary_sem, 0) };
        assert!(unsafe { scan_channel_fences(from_mut(ctx)) });
        assert_eq!(ch.notified_fence.load(Ordering::Acquire), None);
        // Sibling completes 0: scan advances notified_fence to Some(0) and retires fence 0.
        unsafe { core::ptr::write_volatile(&mut sibling_sem, 0) };
        assert!(unsafe { scan_channel_fences(from_mut(ctx)) });
        assert_eq!(ch.notified_fence.load(Ordering::Acquire), Some(0));
        assert_eq!(ch.siblings[1].submitted_fence.load(Ordering::Acquire), None);
        run_completion(ctx, 0);
        assert_eq!(ctx.tracking[0].outstanding(), 0);
        assert_eq!(trace.packets, [[1, 0, 0, 0, 0, 0]]);
        assert_eq!(
            unsafe { dxgk_ddi_reset_from_timeout(from_mut(ctx).cast()) },
            0
        );
        unsafe { ExFreePoolWithTag(ctx.hw_exec.cast(), NVWIN_POOL_TAG) };
        ctx.hw_exec = null_mut();
    });
}

#[test]
fn active_lanes_mask_tracks_and_clears_retired_lane() {
    with_adapter(|ctx| {
        ctx.adapter.lifecycle = nv_win_core::gpu::AdapterLifecycle::Started;
        ctx.access.bind();
        let mut trace = InterruptTrace::default();
        set_trace(ctx, &mut trace);
        ctx.hw_exec = unsafe { HwExecManager::alloc_uninit() };
        assert!(!ctx.hw_exec.is_null());
        let hw = unsafe { &mut *ctx.hw_exec };
        let mut sem: u64 = 1;
        let ch = &mut hw.channels[0];
        ch.context_handle = 9;
        ch.chan_handle = 2;
        ch.node_ordinal = 0;
        ch.in_use = true;
        ch.ready = true;
        ch.engine_ordinal.store(0, Ordering::Release);
        ch.sem_cpu_va
            .store(from_mut(&mut sem) as u64, Ordering::Release);
        hw.active_channel_mask[0].store(1, Ordering::Release);
        ch.submitted_fence.store(1, Ordering::Release);
        ch.notified_fence.store(1, Ordering::Release);
        let ticket = accept_submission(&ctx.lanes[0], &mut ctx.tracking[0], 1, 1, 9, true);
        assert!(ctx.tracking[0].begin_issue(ticket, 2, 10));
        assert!(ctx.tracking[0].end_issue(ticket, false));
        mark_lane_active(&ctx.lane_mask_used, &ctx.active_lanes_mask, 0);
        assert_eq!(ctx.active_lanes_mask[0].load(Ordering::Acquire), 1);

        // Retiring lane 0 clears its bit in active_lanes_mask once drained.
        assert!(!unsafe { service_deferred_submissions_ex(ctx, true) });
        assert_eq!(ctx.tracking[0].outstanding(), 0);
        assert_eq!(ctx.active_lanes_mask[0].load(Ordering::Acquire), 0);
        assert_eq!(trace.packets, [[1, 1, 0, 0, 0, 0]]);

        unsafe { ExFreePoolWithTag(ctx.hw_exec.cast(), NVWIN_POOL_TAG) };
        ctx.hw_exec = null_mut();
    });
}

#[test]
fn poller_retire_gate_skips_non_paging_lanes_until_fence_advances() {
    with_adapter(|ctx| {
        ctx.adapter.lifecycle = nv_win_core::gpu::AdapterLifecycle::Started;
        ctx.access.bind();
        let mut trace = InterruptTrace::default();
        set_trace(ctx, &mut trace);
        let mem = unsafe {
            ExAllocatePool2(
                POOL_FLAG_NON_PAGED,
                core::mem::size_of::<crate::hw_exec::HwExecManager>(),
                NVWIN_POOL_TAG,
            )
        };
        assert!(!mem.is_null());
        unsafe {
            core::ptr::write_bytes(
                mem.cast::<u8>(),
                0,
                core::mem::size_of::<crate::hw_exec::HwExecManager>(),
            );
        }
        ctx.hw_exec = mem.cast();
        let hw = unsafe { &mut *ctx.hw_exec };
        let mut sem: u64 = 0;
        let ch = &mut hw.channels[0];
        ch.context_handle = 7;
        ch.chan_handle = 1;
        ch.node_ordinal = 0;
        ch.in_use = true;
        ch.ready = true;
        ch.engine_ordinal.store(0, Ordering::Release);
        ch.sem_cpu_va
            .store(from_mut(&mut sem) as u64, Ordering::Release);
        hw.active_channel_mask[0].store(1, Ordering::Release);
        ch.submitted_fence.store(1, Ordering::Release);
        let ticket = accept_submission(&ctx.lanes[0], &mut ctx.tracking[0], 1, 1, 7, true);
        assert!(ctx.tracking[0].begin_issue(ticket, 1, 10));
        assert!(ctx.tracking[0].end_issue(ticket, false));

        // Before GPU writes fence 1: pending=true, advanced=false.
        assert_eq!(
            unsafe { scan_channel_fences_ex(from_mut(ctx)) },
            (true, false)
        );
        // Even if notified_fence is already populated, fences_advanced=false with empty d3d_q
        // skips retiring non-paging lane 0 while keeping any_pending=true.
        ch.notified_fence.store(1, Ordering::Release);
        assert!(unsafe { service_deferred_submissions_ex(ctx, false) });
        assert_eq!(ctx.tracking[0].outstanding(), 1);
        assert!(trace.packets.is_empty());

        // Reset notified_fence and let GPU complete fence 1: scan_channel_fences_ex reports
        // advanced=true and service_deferred_submissions_ex(ctx, true) retires lane 0.
        ch.notified_fence.clear();
        unsafe { core::ptr::write_volatile(&mut sem, 1) };
        assert_eq!(
            unsafe { scan_channel_fences_ex(from_mut(ctx)) },
            (true, true)
        );
        assert!(!unsafe { service_deferred_submissions_ex(ctx, true) });
        assert_eq!(ctx.tracking[0].outstanding(), 0);
        assert_eq!(trace.packets, [[1, 1, 0, 0, 0, 0]]);

        unsafe { ExFreePoolWithTag(ctx.hw_exec.cast(), NVWIN_POOL_TAG) };
        ctx.hw_exec = null_mut();
    });
}

#[test]
fn fresh_channel_does_not_falsely_retire_zero_or_high_half_fence() {
    for fence in [0u32, u32::MAX, 0x8000_0001] {
        with_adapter(|ctx| {
            ctx.adapter.lifecycle = nv_win_core::gpu::AdapterLifecycle::Started;
            ctx.access.bind();
            let mut trace = InterruptTrace::default();
            set_trace(ctx, &mut trace);
            ctx.hw_exec = unsafe { HwExecManager::alloc_uninit() };
            assert!(!ctx.hw_exec.is_null());
            let mut semaphore = 0u64;
            let hw = unsafe { &mut *ctx.hw_exec };
            let ch = &mut hw.channels[0];
            ch.node_ordinal = 0;
            ch.chan_handle = 1;
            ch.context_handle = 7;
            ch.in_use = true;
            ch.ready = true;
            ch.sem_cpu_va
                .store(from_mut(&mut semaphore) as u64, Ordering::Release);
            let ticket = accept_submission(&ctx.lanes[0], &mut ctx.tracking[0], 1, fence, 7, true);
            assert!(ctx.tracking[0].begin_issue(ticket, 1, 10));
            assert!(ctx.tracking[0].end_issue(ticket, false));
            run_completion(ctx, 0);
            let outstanding = ctx.tracking[0].outstanding();
            unsafe { ExFreePoolWithTag(ctx.hw_exec.cast(), NVWIN_POOL_TAG) };
            ctx.hw_exec = null_mut();
            assert_eq!(
                outstanding, 1,
                "fresh channel falsely retired fence {fence:#x}"
            );
            assert!(trace.packets.is_empty());
        });
    }
}

#[test]
fn set_stable_power_state_validates_guards_and_requires_live_gsp() {
    // Null adapter or null args are safe no-ops.
    let mut arg = 1u32;
    unsafe { dxgk_ddi_set_stable_power_state(null_mut(), from_mut(&mut arg).cast()) };
    with_adapter(|ctx| {
        unsafe { dxgk_ddi_set_stable_power_state(from_mut(ctx).cast(), null_mut()) };
        // Unstarted adapter ignores enable requests.
        unsafe { dxgk_ddi_set_stable_power_state(from_mut(ctx).cast(), from_mut(&mut arg).cast()) };
        assert!(!ctx.wddm_state.stable_power_state);
        // Started adapter without a live GSP RM session never fabricates state changes.
        ctx.adapter.lifecycle = nv_win_core::gpu::AdapterLifecycle::Started;
        unsafe { dxgk_ddi_set_stable_power_state(from_mut(ctx).cast(), from_mut(&mut arg).cast()) };
        assert!(!ctx.wddm_state.stable_power_state);
        // Disable without a live GSP session preserves prior state instead of falsely clearing it.
        ctx.wddm_state.stable_power_state = true;
        for disable_val in [2u32, u32::MAX, 0u32] {
            arg = disable_val;
            unsafe {
                dxgk_ddi_set_stable_power_state(from_mut(ctx).cast(), from_mut(&mut arg).cast())
            };
            assert!(
                ctx.wddm_state.stable_power_state,
                "missing GSP backend must preserve prior state on disable {disable_val:#x}"
            );
        }
    });
}

#[test]
fn query_current_fence_absorbs_invalid_arguments_and_preserves_output() {
    let mut query = QueryCurrentFence {
        current_fence: 0x1234_5678,
        node_ordinal: 0,
        engine_ordinal: 0,
    };
    assert_eq!(
        unsafe { dxgk_ddi_query_current_fence(null_mut(), from_mut(&mut query).cast()) },
        0
    );
    assert_eq!(query.current_fence, 0x1234_5678);
    with_adapter(|ctx| {
        assert_eq!(
            unsafe { dxgk_ddi_query_current_fence(from_mut(ctx).cast(), null_mut()) },
            0
        );
        for (node, engine) in [(99u32, 0u32), (0, 1), (u32::MAX, u32::MAX)] {
            let mut bad = QueryCurrentFence {
                current_fence: 0xdead_beef,
                node_ordinal: node,
                engine_ordinal: engine,
            };
            assert_eq!(
                unsafe {
                    dxgk_ddi_query_current_fence(from_mut(ctx).cast(), from_mut(&mut bad).cast())
                },
                0
            );
            assert_eq!(bad.current_fence, 0xdead_beef);
        }
    });
}

#[test]
fn adapter_perf_data_uses_shared_memory_clock_even_if_temperature_fallback_cannot_allocate() {
    with_adapter(|ctx| {
        ctx.gsp_session = unsafe { GspRuntimeSession::alloc_uninit() };
        let session = ctx.gsp_session;
        let gsp = unsafe { session.as_mut().unwrap() };
        gsp.mock_subscription();
        gsp.mock_shared_readings(1);
        crate::host::fail_next_allocation();
        let data = unsafe { adapter_perf_data(ctx) };
        assert_eq!((data.memory_khz, data.temp_deci_c), (405_000, 420));
        // The first query must have left the allocation failure for the fallback.
        unsafe { (*session).mock_shared_readings(0) };
        let data = unsafe { adapter_perf_data(ctx) };
        assert_eq!((data.memory_khz, data.temp_deci_c), (405_000, 0));
        assert_eq!(unsafe { (*session).rpc_seq }, 0);
        unsafe { (*session).mock_shared_readings(1) };
        crate::host::set_irql(2);
        let data = unsafe { adapter_perf_data(ctx) };
        crate::host::set_irql(0);
        assert_eq!(data, Default::default());
        ctx.gsp_session = null_mut();
        unsafe { GspRuntimeSession::destroy(session) };
    });
}

#[test]
fn perf_data_queries_require_exact_sizes_and_preserve_node_latency() {
    with_adapter(|ctx| {
        let adapter = from_mut(ctx).cast();
        // NodePerfData requires exact 0x2C output size (rejects 0x20, 0x2B, and 0x30).
        for bad_len in [0x20usize, 0x2b, 0x30] {
            let mut buf = [0xa5u8; 0x30];
            let mut q = DxgkArgQueryAdapterInfo {
                r#type: QueryAdapterInfoType::NodePerfData as u32,
                _pad0: 0,
                input_data: null_mut(),
                input_data_size: 0,
                _pad1: 0,
                output_data: buf.as_mut_ptr().cast(),
                output_data_size: bad_len as u32,
                flags: 0,
                h_kmd_process_handle: null_mut(),
            };
            assert_eq!(
                unsafe { dxgk_ddi_query_adapter_info(adapter, from_mut(&mut q).cast()) },
                NtStatus::INVALID_PARAMETER.raw(),
                "NodePerfData must reject output size {bad_len:#x}"
            );
        }
        // Valid 0x2C NodePerfData clears [0..0x24] and preserves MaxTransitionLatency [0x24..0x2C].
        let mut node_buf = [0xa5u8; 0x2c];
        let latency = 0x1122_3344_5566_7788u64;
        node_buf[0x24..0x2c].copy_from_slice(&latency.to_le_bytes());
        let mut q = DxgkArgQueryAdapterInfo {
            r#type: QueryAdapterInfoType::NodePerfData as u32,
            _pad0: 0,
            input_data: null_mut(),
            input_data_size: 0,
            _pad1: 0,
            output_data: node_buf.as_mut_ptr().cast(),
            output_data_size: 0x2c,
            flags: 0,
            h_kmd_process_handle: null_mut(),
        };
        assert_eq!(
            unsafe { dxgk_ddi_query_adapter_info(adapter, from_mut(&mut q).cast()) },
            0
        );
        assert_eq!(
            u64::from_le_bytes(node_buf[0x24..0x2c].try_into().unwrap()),
            latency
        );
        // AdapterPerfData requires exact 0x35 output size (rejects 0x34 and 0x38).
        for bad_len in [0x34usize, 0x38] {
            let mut buf = [0xa5u8; 0x38];
            let mut q = DxgkArgQueryAdapterInfo {
                r#type: QueryAdapterInfoType::AdapterPerfData as u32,
                _pad0: 0,
                input_data: null_mut(),
                input_data_size: 0,
                _pad1: 0,
                output_data: buf.as_mut_ptr().cast(),
                output_data_size: bad_len as u32,
                flags: 0,
                h_kmd_process_handle: null_mut(),
            };
            assert_eq!(
                unsafe { dxgk_ddi_query_adapter_info(adapter, from_mut(&mut q).cast()) },
                NtStatus::INVALID_PARAMETER.raw(),
                "AdapterPerfData must reject output size {bad_len:#x}"
            );
        }
        // Valid 0x35 AdapterPerfData clears all 53 bytes without fabricated power (73) when no live provider.
        let mut adp_buf = [0xa5u8; 0x35];
        let mut q = DxgkArgQueryAdapterInfo {
            r#type: QueryAdapterInfoType::AdapterPerfData as u32,
            _pad0: 0,
            input_data: null_mut(),
            input_data_size: 0,
            _pad1: 0,
            output_data: adp_buf.as_mut_ptr().cast(),
            output_data_size: 0x35,
            flags: 0,
            h_kmd_process_handle: null_mut(),
        };
        assert_eq!(
            unsafe { dxgk_ddi_query_adapter_info(adapter, from_mut(&mut q).cast()) },
            0
        );
        assert_eq!(
            u32::from_le_bytes(adp_buf[0x2c..0x30].try_into().unwrap()),
            0
        );
        assert_eq!(adp_buf[0x34], 0);
    });
}

#[test]
fn acpi_and_power_component_queries_match_p14_p15_contracts() {
    // P14: null adapter returns STATUS_INVALID_PARAMETER and preserves caller out_flags.
    let mut flags = 0x1234_5678u32;
    assert_eq!(
        unsafe { dxgk_ddi_notify_acpi_event(null_mut(), 2, 1, null_mut(), &mut flags) },
        NtStatus::INVALID_PARAMETER.raw()
    );
    assert_eq!(flags, 0x1234_5678);
    with_adapter(|ctx| {
        let adapter = from_mut(ctx).cast();
        // Valid adapter succeeds and clears out_flags (optional null out_flags also accepted).
        assert_eq!(
            unsafe { dxgk_ddi_notify_acpi_event(adapter, 2, 1, null_mut(), &mut flags) },
            0
        );
        assert_eq!(flags, 0);
        assert_eq!(
            unsafe { dxgk_ddi_notify_acpi_event(adapter, 2, 1, null_mut(), null_mut()) },
            0
        );
        // P15 QAI 7 PowerComponentInfo: null/short output rejected; disabled provider clears 0x150 bytes and succeeds even with null input.
        let mut short_buf = [0xa5u8; 0x14f];
        let mut q_short = DxgkArgQueryAdapterInfo {
            r#type: QueryAdapterInfoType::PowerComponentInfo as u32,
            _pad0: 0,
            input_data: null_mut(),
            input_data_size: 0,
            _pad1: 0,
            output_data: short_buf.as_mut_ptr().cast(),
            output_data_size: 0x14f,
            flags: 0,
            h_kmd_process_handle: null_mut(),
        };
        assert_eq!(
            unsafe { dxgk_ddi_query_adapter_info(adapter, from_mut(&mut q_short).cast()) },
            NtStatus::INVALID_PARAMETER.raw()
        );
        let mut info_buf = [0xa5u8; 0x150];
        let mut q_ok = DxgkArgQueryAdapterInfo {
            r#type: QueryAdapterInfoType::PowerComponentInfo as u32,
            _pad0: 0,
            input_data: null_mut(),
            input_data_size: 0,
            _pad1: 0,
            output_data: info_buf.as_mut_ptr().cast(),
            output_data_size: 0x150,
            flags: 0,
            h_kmd_process_handle: null_mut(),
        };
        assert_eq!(
            unsafe { dxgk_ddi_query_adapter_info(adapter, from_mut(&mut q_ok).cast()) },
            0
        );
        assert!(info_buf.iter().all(|&b| b == 0));
    });
}

#[test]
fn power_component_callbacks_translate_disabled_status_and_preserve_bytes_returned() {
    let guid = [0x11u8; 16];
    let mut bytes_returned = 0x5555usize;
    assert_eq!(
        unsafe { dxgk_ddi_set_power_component_f_state(null_mut(), 0, 0) },
        NtStatus::INVALID_PARAMETER.raw()
    );
    assert_eq!(
        unsafe {
            dxgk_ddi_power_runtime_control_request(
                null_mut(),
                &guid,
                null_mut(),
                0,
                null_mut(),
                0,
                &mut bytes_returned,
            )
        },
        NtStatus::INVALID_PARAMETER.raw()
    );
    assert_eq!(bytes_returned, 0x5555);
    with_adapter(|ctx| {
        let adapter = from_mut(ctx).cast();
        // Disabled power-component provider translates 0xC000_00BB -> 0xC000_000D.
        assert_eq!(
            unsafe { dxgk_ddi_set_power_component_f_state(adapter, 0, 0) },
            NtStatus::INVALID_PARAMETER.raw()
        );
        assert_eq!(
            unsafe {
                dxgk_ddi_power_runtime_control_request(
                    adapter,
                    core::ptr::null(),
                    null_mut(),
                    0,
                    null_mut(),
                    0,
                    &mut bytes_returned,
                )
            },
            NtStatus::INVALID_PARAMETER.raw()
        );
        assert_eq!(
            unsafe {
                dxgk_ddi_power_runtime_control_request(
                    adapter,
                    &guid,
                    null_mut(),
                    0,
                    null_mut(),
                    0,
                    &mut bytes_returned,
                )
            },
            NtStatus::INVALID_PARAMETER.raw()
        );
        assert_eq!(bytes_returned, 0x5555);
    });
    // P18 DxgkDdiSetPowerPState unconditionally returns STATUS_SUCCESS.
    assert_eq!(
        unsafe { dxgk_ddi_set_power_p_state(null_mut(), u32::MAX, u32::MAX) },
        0
    );
}

#[test]
fn umdriver_private_publishes_live_vram_and_cpu_aperture_wide_fields() {
    with_adapter(|ctx| {
        ctx.rm_server.set_vram_total(0x0000_0007_f000_0000);
        ctx.wddm_state.add_cpu_aperture_bytes(256 * 4096);
        let adapter = from_mut(ctx).cast();
        let mut buf = std::vec![0u8; nv_win_abi::wddm::UMDRIVERPRIVATE_SIZE_621];
        let mut q = DxgkArgQueryAdapterInfo {
            r#type: QueryAdapterInfoType::UmDriverPrivate as u32,
            _pad0: 0,
            input_data: null_mut(),
            input_data_size: 0,
            _pad1: 0,
            output_data: buf.as_mut_ptr().cast(),
            output_data_size: buf.len() as u32,
            flags: 0,
            h_kmd_process_handle: null_mut(),
        };
        assert_eq!(
            unsafe { dxgk_ddi_query_adapter_info(adapter, from_mut(&mut q).cast()) },
            0
        );
        assert_eq!(
            u64::from_le_bytes(buf[0xcdd0..0xcdd8].try_into().unwrap()),
            0x0000_0007_f000_0000
        );
        assert_eq!(
            u64::from_le_bytes(buf[0xcdd8..0xcde0].try_into().unwrap()),
            256 * 4096
        );
    });
}

#[test]
fn an_escape_client_belongs_to_the_calling_process() {
    with_adapter(|ctx| {
        let mut packet = crate::process_exit::tests::root_request();
        let mut escape: DxgkArgEscape = unsafe { core::mem::zeroed() };
        escape.private_driver_data = packet.as_mut_ptr().cast();
        escape.private_driver_data_size = packet.len() as u32;
        assert_eq!(unsafe { dxgk_ddi_escape(from_mut(ctx).cast(), &escape) }, 0);
        assert_eq!(packet[0x48..0x4c], [0; 4]);
        let pid = crate::process_exit::current_process();
        assert!(!ctx.rm_server.release_process_client(pid + 1));
        assert!(ctx.rm_server.release_process_client(pid));
        assert!(!ctx.rm_server.release_process_client(pid));
    });
}

// DxgkDdiQueryAdapterInfo may run on several threads at once, and the full
// private record reads the live clocks from the firmware (2080_1037h). The
// device guard is what serialises those readers: while it is held, a reader
// reaches neither the session nor the command queue registers.
#[test]
fn adapter_queries_reach_the_firmware_one_at_a_time() {
    use nv_win_abi::wddm::{PciResourceBar, UMDRIVERPRIVATE_SIZE_621};
    use nv_win_core::gpu::gsp_rpc::NV_PGSP_QUEUE_HEAD_0;
    use nv_win_core::gpu::AdapterLifecycle;

    fn query(adapter: usize) -> (NtStatusRaw, [u8; 12]) {
        let mut buf = std::vec![0u8; UMDRIVERPRIVATE_SIZE_621];
        let mut q: DxgkArgQueryAdapterInfo = unsafe { core::mem::zeroed() };
        q.r#type = QueryAdapterInfoType::UmDriverPrivate as u32;
        q.output_data = buf.as_mut_ptr().cast();
        q.output_data_size = buf.len() as u32;
        let status = unsafe { dxgk_ddi_query_adapter_info(adapter as Pvoid, &mut q) };
        (status, buf[0xa8..0xb4].try_into().unwrap())
    }

    with_adapter(|ctx| {
        let base = crate::host::pool_balance();
        ctx.bar0_map = unsafe {
            MappedBar0::map(PciResourceBar {
                physical_address: 0x10000,
                size: 0x112000,
                ..Default::default()
            })
        }
        .unwrap();
        ctx.gsp_session = unsafe { GspRuntimeSession::alloc_uninit() };
        assert!(!ctx.gsp_session.is_null());
        let session = ctx.gsp_session;
        {
            let s = unsafe { &mut *session };
            s.shm_dma = unsafe {
                crate::dma::DmaAllocation::alloc_coherent(
                    s.queues.total_bytes() as usize,
                    crate::dma::DEFAULT_DMA_MAX_PHYS,
                )
            };
            assert!(s.shm_dma.is_some());
            s.static_info.internal_client = 11;
            s.internal_subdevice = 22;
            s.ready = true;
        }
        ctx.adapter.lifecycle = AdapterLifecycle::Started;
        // From here the context is shared: it is used through this address
        // only, as Dxgkrnl passes it to concurrent callbacks.
        let adapter = from_mut(ctx) as usize;
        let ptr = adapter as *const WddmAdapterContext;
        let health = unsafe { &raw mut (*session).health };
        let issued = || unsafe {
            (
                (&raw const (*session).rpc_seq).read(),
                MappedBar0::registers(&raw const (*ptr).bar0_map).read32(NV_PGSP_QUEUE_HEAD_0),
            )
        };

        // One reader alone: the firmware does not answer in this fixture, so
        // the control times out and the per-family clocks stay.
        let before = issued();
        let (status, family) = query(adapter);
        assert_eq!(status, 0);
        let alone = issued();
        let step = (
            alone.0.wrapping_sub(before.0),
            alone.1.wrapping_sub(before.1),
        );
        assert!(step.0 != 0 && step.1 != 0, "the control was not issued");
        // That was one unanswered request. Three more in a row would mark
        // this firmware fatal before the last reader sends, so the run
        // starts again here; this test is about the lock, not that rule.
        unsafe { health.write(nv_win_core::gpu::gsp_rpc::SessionHealth::new()) };

        let finished = AtomicU32::new(0);
        let guard = GspLockGuard::acquire(unsafe { &(*ptr).gsp_lock });
        std::thread::scope(|scope| {
            let readers: std::vec::Vec<_> = (0..3)
                .map(|_| {
                    scope.spawn(|| {
                        let result = query(adapter);
                        finished.fetch_add(1, Ordering::SeqCst);
                        result
                    })
                })
                .collect();
            for _ in 0..50 {
                std::thread::sleep(std::time::Duration::from_millis(1));
                assert_eq!(finished.load(Ordering::SeqCst), 0);
                assert_eq!(issued(), alone);
            }
            drop(guard);
            for reader in readers {
                assert_eq!(reader.join().unwrap(), (0, family));
            }
        });
        // Each reader issued exactly one control: no sequence number or
        // queue position was lost to a second writer.
        assert_eq!(
            issued(),
            (
                alone.0.wrapping_add(3 * step.0),
                alone.1.wrapping_add(3 * step.1)
            )
        );
        assert_eq!(unsafe { (*ptr).gsp_lock.word.load(Ordering::SeqCst) }, 0);

        let ctx = unsafe { &mut *(adapter as *mut WddmAdapterContext) };
        ctx.adapter.lifecycle = AdapterLifecycle::Stopped;
        unsafe {
            (*session).ready = false;
            GspRuntimeSession::destroy(session);
            ctx.bar0_map.unmap();
        }
        ctx.gsp_session = null_mut();
        assert_eq!(crate::host::pool_balance(), base);
    });
}

#[test]
fn set_power_state_distinguishes_adapter_child_and_zero_uid() {
    assert_eq!(
        unsafe { dxgk_ddi_set_power_state(null_mut(), u32::MAX, 1, 0) },
        NtStatus::INVALID_PARAMETER.raw()
    );
    with_adapter(|ctx| {
        let arg = from_mut(ctx).cast();
        // Invalid device power states (0, 5) return STATUS_INVALID_PARAMETER.
        for bad_state in [0u32, 5u32, u32::MAX] {
            assert_eq!(
                unsafe { dxgk_ddi_set_power_state(arg, u32::MAX, bad_state, 0) },
                NtStatus::INVALID_PARAMETER.raw()
            );
        }
        assert_eq!(ctx.wddm_state.power_state, 1);
        // HardwareUid == 0 succeeds without mutating adapter power_state.
        assert_eq!(unsafe { dxgk_ddi_set_power_state(arg, 0, 4, 0) }, 0);
        assert_eq!(ctx.wddm_state.power_state, 1);
        // Child UID (e.g. monitor 0x100) succeeds without putting the adapter in D3.
        assert_eq!(unsafe { dxgk_ddi_set_power_state(arg, 0x100, 4, 0) }, 0);
        assert_eq!(ctx.wddm_state.power_state, 1);
        // Adapter UID (0xFFFF_FFFF) updates adapter power_state and internal state.
        assert_eq!(unsafe { dxgk_ddi_set_power_state(arg, u32::MAX, 4, 3) }, 0);
        assert_eq!(ctx.wddm_state.power_state, 4);
        assert_eq!(unsafe { dxgk_ddi_set_power_state(arg, u32::MAX, 1, 0) }, 0);
        assert_eq!(ctx.wddm_state.power_state, 1);
        // Sleep/hibernate gate runs through the DDI callback before UID dispatch.
        ctx.wddm_state.sleep_hibernate_gated = true;
        assert_eq!(
            unsafe { dxgk_ddi_set_power_state(arg, 0, 1, 2) },
            nv_win_core::wddm_state::WddmState::STATUS_POWER_SLEEP_GATED as NtStatusRaw
        );
        assert_eq!(
            unsafe { dxgk_ddi_set_power_state(arg, 0x100, 1, 3) },
            nv_win_core::wddm_state::WddmState::STATUS_POWER_HIBERNATE_GATED as NtStatusRaw
        );
    });
}

#[test]
fn stopping_client_channels_keeps_the_paging_lanes_records() {
    with_adapter(|ctx| {
        let paging = gp_lane(nv_win_core::wddm_state::PAGING_NODE, 0).unwrap();
        let client = (0..GP_LANES).find(|&l| !paging_lane(l)).unwrap();
        assert!(paging_lane(paging) && paging_lane(paging + 7));
        for lane in [paging, client] {
            accept_submission(&ctx.lanes[lane], &mut ctx.tracking[lane], 1, 1, 7, true);
            assert_eq!(ctx.tracking[lane].outstanding(), 1);
        }
        // The watchdog's stop: client lanes only.
        discard_records(&mut ctx.tracking, true);
        assert_eq!(ctx.tracking[paging].outstanding(), 1);
        assert_eq!(ctx.tracking[client].outstanding(), 0);
        // The timeout reset: every lane.
        discard_records(&mut ctx.tracking, false);
        assert_eq!(ctx.tracking[paging].outstanding(), 0);
    });
}

/// A stop must be able to finish when GSP-RM is fatal or the GPU is gone: no request can
/// release the channels then, on this attempt or a later one. A working GSP-RM that
/// refuses a release still fails the stop, as before.
#[test]
fn a_stop_finishes_when_the_firmware_can_no_longer_release_channels() {
    use crate::dxgk::{stop_teardown, StopTeardown};
    assert_eq!(stop_teardown(true, false), StopTeardown::Freed);
    assert_eq!(stop_teardown(true, true), StopTeardown::Freed);
    assert_eq!(stop_teardown(false, false), StopTeardown::Held);
    assert_eq!(stop_teardown(false, true), StopTeardown::Abandoned);
}

#[test]
fn admin_gr_get_info_enforces_client_handle_scoping() {
    use nv_win_abi::wddm::{
        esc_id, NvlEscapeHeader, RmAlloc21, NVL_ESC_CLIENT_SIGNATURE, NVL_ESC_HEADER_BYTES,
        NVL_ESC_SIGNATURE, NVL_ESC_VERSION_1_2,
    };
    use nv_win_abi::{NvStatus, Wire};
    use nv_win_core::rmapi::{rm_class, RmServer};

    let alloc = |rm: &mut RmServer, h_root: u32, h_parent: u32, h_new: u32, class: u32| -> u32 {
        let total = NVL_ESC_HEADER_BYTES + RmAlloc21::SIZE;
        let mut buf = std::vec![0u8; total];
        NvlEscapeHeader {
            signature: NVL_ESC_SIGNATURE,
            version: NVL_ESC_VERSION_1_2,
            size: total as u32,
            client_signature: NVL_ESC_CLIENT_SIGNATURE,
            escape_id: esc_id::RM_ALLOC_NVOS21,
            reserved0: [0; 3],
            context_id: 0,
            reserved1: [0; 3],
        }
        .encode(&mut buf[..NVL_ESC_HEADER_BYTES])
        .unwrap();
        RmAlloc21 {
            h_root,
            h_parent,
            h_new,
            class,
            params: 0,
            status: 0,
            _pad: 0,
        }
        .encode(&mut buf[NVL_ESC_HEADER_BYTES..])
        .unwrap();
        rm.dispatch_nvl_escape(None, &mut buf).unwrap();
        let out = RmAlloc21::decode(&buf[NVL_ESC_HEADER_BYTES..]).unwrap();
        assert_eq!(out.status, NvStatus::OK.0);
        out.h_new
    };

    with_adapter(|ctx| {
        let client_a = alloc(&mut ctx.rm_server, 0, 0, 0, rm_class::NV01_ROOT_CLIENT);
        let dev_a = alloc(
            &mut ctx.rm_server,
            client_a,
            client_a,
            0x0080_0001,
            rm_class::NV01_DEVICE_0,
        );
        let sub_a = alloc(
            &mut ctx.rm_server,
            client_a,
            dev_a,
            0x2080_0001,
            rm_class::NV20_SUBDEVICE_0,
        );
        let client_b = alloc(&mut ctx.rm_server, 0, 0, 0, rm_class::NV01_ROOT_CLIENT);

        let ctx_ptr = core::ptr::from_mut(ctx);
        // Cross-client 0x2080_1201 must fail with OBJECT_NOT_FOUND (0x57) without touching user memory.
        let (mut copied_in, mut copied_out) = (false, false);
        let st = unsafe {
            crate::admin::admin_gr_get_info(
                ctx_ptr,
                client_b,
                sub_a,
                1,
                0x20000,
                |_, _| {
                    copied_in = true;
                    true
                },
                |_, _| {
                    copied_out = true;
                    true
                },
            )
        };
        assert_eq!(st, NvStatus::OBJECT_NOT_FOUND);
        assert!(!copied_in && !copied_out);

        // Unknown client must fail with INVALID_CLIENT (0x22) without touching user memory.
        let st = unsafe {
            crate::admin::admin_gr_get_info(
                ctx_ptr,
                0xdead_beef,
                sub_a,
                1,
                0x20000,
                |_, _| {
                    copied_in = true;
                    true
                },
                |_, _| {
                    copied_out = true;
                    true
                },
            )
        };
        assert_eq!(st, NvStatus::INVALID_CLIENT);
        assert!(!copied_in && !copied_out);

        // Owning client succeeds and populates the GR entry.
        let mut in_entry = [0u8; 8];
        in_entry[0..4].copy_from_slice(&0x10u32.to_le_bytes()); // GR_INFO_INDEX_SHADERCORE_COUNT
        let mut out_entry = [0u8; 8];
        let st = unsafe {
            crate::admin::admin_gr_get_info(
                ctx_ptr,
                client_a,
                sub_a,
                1,
                0x20000,
                |_, dst| {
                    dst.copy_from_slice(&in_entry);
                    true
                },
                |_, src| {
                    out_entry.copy_from_slice(src);
                    true
                },
            )
        };
        assert_eq!(st, NvStatus::OK);
        assert_eq!(&out_entry[0..4], &0x10u32.to_le_bytes());
    });
}

#[test]
fn admin_gpu_get_engines_v1_copies_list_and_enforces_bounds_and_handles() {
    use nv_win_abi::wddm::{
        esc_id, NvlEscapeHeader, RmAlloc21, NVL_ESC_CLIENT_SIGNATURE, NVL_ESC_HEADER_BYTES,
        NVL_ESC_SIGNATURE, NVL_ESC_VERSION_1_2,
    };
    use nv_win_abi::{NvStatus, Wire};
    use nv_win_core::rmapi::engines::{SIZE, STUBBED_CE_CMD};
    use nv_win_core::rmapi::{rm_class, RmServer};

    let alloc = |rm: &mut RmServer, h_root: u32, h_parent: u32, h_new: u32, class: u32| -> u32 {
        let total = NVL_ESC_HEADER_BYTES + RmAlloc21::SIZE;
        let mut buf = std::vec![0u8; total];
        NvlEscapeHeader {
            signature: NVL_ESC_SIGNATURE,
            version: NVL_ESC_VERSION_1_2,
            size: total as u32,
            client_signature: NVL_ESC_CLIENT_SIGNATURE,
            escape_id: esc_id::RM_ALLOC_NVOS21,
            reserved0: [0; 3],
            context_id: 0,
            reserved1: [0; 3],
        }
        .encode(&mut buf[..NVL_ESC_HEADER_BYTES])
        .unwrap();
        RmAlloc21 {
            h_root,
            h_parent,
            h_new,
            class,
            params: 0,
            status: 0,
            _pad: 0,
        }
        .encode(&mut buf[NVL_ESC_HEADER_BYTES..])
        .unwrap();
        rm.dispatch_nvl_escape(None, &mut buf).unwrap();
        let out = RmAlloc21::decode(&buf[NVL_ESC_HEADER_BYTES..]).unwrap();
        assert_eq!(out.status, NvStatus::OK.0);
        out.h_new
    };

    with_adapter(|ctx| {
        let mut inv = [0u8; SIZE];
        inv[0..4].copy_from_slice(&3u32.to_le_bytes());
        inv[4..8].copy_from_slice(&1u32.to_le_bytes());
        inv[8..12].copy_from_slice(&9u32.to_le_bytes());
        inv[12..16].copy_from_slice(&27u32.to_le_bytes());
        assert_eq!(
            ctx.rm_server.engines.discover(|cmd, out| {
                if cmd == STUBBED_CE_CMD {
                    out.copy_from_slice(&0u32.to_le_bytes());
                } else {
                    out.copy_from_slice(&inv);
                }
                Ok(NvStatus::OK)
            }),
            NvStatus::OK
        );

        let client_a = alloc(&mut ctx.rm_server, 0, 0, 0, rm_class::NV01_ROOT_CLIENT);
        let dev_a = alloc(
            &mut ctx.rm_server,
            client_a,
            client_a,
            0x0080_0001,
            rm_class::NV01_DEVICE_0,
        );
        let sub_a = alloc(
            &mut ctx.rm_server,
            client_a,
            dev_a,
            0x2080_0001,
            rm_class::NV20_SUBDEVICE_0,
        );
        let client_b = alloc(&mut ctx.rm_server, 0, 0, 0, rm_class::NV01_ROOT_CLIENT);
        let ctx_ptr = core::ptr::from_mut(ctx);

        // Cross-client query is rejected with OBJECT_NOT_FOUND (0x57) and zero copies.
        let mut p = [0u8; 16];
        p[0..4].copy_from_slice(&4u32.to_le_bytes());
        p[8..16].copy_from_slice(&0x20000u64.to_le_bytes());
        let mut copied = false;
        assert_eq!(
            unsafe {
                crate::admin::admin_gpu_get_engines_v1(ctx_ptr, client_b, sub_a, &mut p, |_, _| {
                    copied = true;
                    true
                })
            },
            NvStatus::OBJECT_NOT_FOUND
        );
        assert!(!copied);

        // NULL engineList returns count = 3 with status OK and zero copies.
        let mut count_only = [0u8; 16];
        assert_eq!(
            unsafe {
                crate::admin::admin_gpu_get_engines_v1(
                    ctx_ptr,
                    client_a,
                    sub_a,
                    &mut count_only,
                    |_, _| {
                        copied = true;
                        true
                    },
                )
            },
            NvStatus::OK
        );
        assert!(!copied);
        assert_eq!(u32::from_le_bytes(count_only[0..4].try_into().unwrap()), 3);

        // Non-NULL engineList with count = 2 < 3 returns BUFFER_TOO_SMALL (0x02) untouched.
        let mut too_small = [0u8; 16];
        too_small[0..4].copy_from_slice(&2u32.to_le_bytes());
        too_small[8..16].copy_from_slice(&0x20000u64.to_le_bytes());
        assert_eq!(
            unsafe {
                crate::admin::admin_gpu_get_engines_v1(
                    ctx_ptr,
                    client_a,
                    sub_a,
                    &mut too_small,
                    |_, _| {
                        copied = true;
                        true
                    },
                )
            },
            NvStatus::BUFFER_TOO_SMALL
        );
        assert!(!copied);
        assert_eq!(u32::from_le_bytes(too_small[0..4].try_into().unwrap()), 2);

        // Non-NULL engineList with count = 4 >= 3 copies all 3 engine IDs and sets count = 3.
        let mut full = [0u8; 16];
        full[0..4].copy_from_slice(&4u32.to_le_bytes());
        full[8..16].copy_from_slice(&0x20000u64.to_le_bytes());
        let mut dst = [0u8; 12];
        assert_eq!(
            unsafe {
                crate::admin::admin_gpu_get_engines_v1(
                    ctx_ptr,
                    client_a,
                    sub_a,
                    &mut full,
                    |va, src| {
                        assert_eq!(va, 0x20000);
                        dst.copy_from_slice(src);
                        true
                    },
                )
            },
            NvStatus::OK
        );
        assert_eq!(u32::from_le_bytes(full[0..4].try_into().unwrap()), 3);
        assert_eq!(
            [
                u32::from_le_bytes(dst[0..4].try_into().unwrap()),
                u32::from_le_bytes(dst[4..8].try_into().unwrap()),
                u32::from_le_bytes(dst[8..12].try_into().unwrap()),
            ],
            [1, 9, 27]
        );

        // User-copy failure returns INVALID_ARGUMENT and leaves params untouched.
        let mut copy_fail = [0u8; 16];
        copy_fail[0..4].copy_from_slice(&4u32.to_le_bytes());
        copy_fail[8..16].copy_from_slice(&0x20000u64.to_le_bytes());
        let before = copy_fail;
        assert_eq!(
            unsafe {
                crate::admin::admin_gpu_get_engines_v1(
                    ctx_ptr,
                    client_a,
                    sub_a,
                    &mut copy_fail,
                    |_, _| false,
                )
            },
            NvStatus::INVALID_ARGUMENT
        );
        assert_eq!(copy_fail, before);
    });
}

#[test]
fn admin_nvos54_gr_get_info_preserves_ioctl_header_and_encodes_status_at_payload_off() {
    use nv_win_abi::wddm::{
        esc_id, NvAdminIoctlHeader, NvlEscapeHeader, RmAlloc21, NVL_ESC_CLIENT_SIGNATURE,
        NVL_ESC_HEADER_BYTES, NVL_ESC_SIGNATURE, NVL_ESC_VERSION_1_2,
    };
    use nv_win_abi::{NvStatus, RmControl, Wire};
    use nv_win_core::rmapi::{rm_class, RmServer};

    let alloc = |rm: &mut RmServer, h_root: u32, h_parent: u32, h_new: u32, class: u32| -> u32 {
        let mut buf = [0u8; NVL_ESC_HEADER_BYTES + RmAlloc21::SIZE];
        NvlEscapeHeader {
            signature: NVL_ESC_SIGNATURE,
            version: NVL_ESC_VERSION_1_2,
            size: buf.len() as u32,
            client_signature: NVL_ESC_CLIENT_SIGNATURE,
            escape_id: esc_id::RM_ALLOC_NVOS21,
            reserved0: [0; 3],
            context_id: 0,
            reserved1: [0; 3],
        }
        .encode(&mut buf[..NVL_ESC_HEADER_BYTES])
        .unwrap();
        RmAlloc21 {
            h_root,
            h_parent,
            h_new,
            class,
            params: 0,
            status: 0,
            _pad: 0,
        }
        .encode(&mut buf[NVL_ESC_HEADER_BYTES..])
        .unwrap();
        rm.dispatch_nvl_escape(None, &mut buf).unwrap();
        let out = RmAlloc21::decode(&buf[NVL_ESC_HEADER_BYTES..]).unwrap();
        assert_eq!(out.status, NvStatus::OK.0);
        out.h_new
    };

    with_adapter(|ctx| {
        let client_a = alloc(&mut ctx.rm_server, 0, 0, 0, rm_class::NV01_ROOT_CLIENT);
        let dev_a = alloc(
            &mut ctx.rm_server,
            client_a,
            client_a,
            0x0080_0001,
            rm_class::NV01_DEVICE_0,
        );
        let sub_a = alloc(
            &mut ctx.rm_server,
            client_a,
            dev_a,
            0x2080_0001,
            rm_class::NV20_SUBDEVICE_0,
        );
        let client_b = alloc(&mut ctx.rm_server, 0, 0, 0, rm_class::NV01_ROOT_CLIENT);
        let ctx_ptr = core::ptr::from_mut(ctx);

        const ESC_LEN: usize = NVL_ESC_HEADER_BYTES + RmControl::SIZE;
        const TOTAL: usize = NvAdminIoctlHeader::SIZE + ESC_LEN;
        const PAYLOAD_OFF: usize = NvAdminIoctlHeader::SIZE + NVL_ESC_HEADER_BYTES;

        let build_buf = |h_client: u32, h_object: u32, params_ptr: u64| {
            let mut buf = [0u8; TOTAL];
            NvAdminIoctlHeader {
                adapter_id: 0,
                flags: 0,
                escape_size: ESC_LEN as u32,
            }
            .encode(&mut buf[..NvAdminIoctlHeader::SIZE])
            .unwrap();
            NvlEscapeHeader {
                signature: NVL_ESC_SIGNATURE,
                version: NVL_ESC_VERSION_1_2,
                size: ESC_LEN as u32,
                client_signature: NVL_ESC_CLIENT_SIGNATURE,
                escape_id: esc_id::RM_CONTROL,
                reserved0: [0; 3],
                context_id: 0,
                reserved1: [0, 0, 0xdead_beef],
            }
            .encode(&mut buf[NvAdminIoctlHeader::SIZE..PAYLOAD_OFF])
            .unwrap();
            RmControl {
                h_client,
                h_object,
                cmd: 0x2080_1201,
                flags: 0,
                params: params_ptr,
                params_size: 16,
                status: 0x1234_5678,
            }
            .encode(&mut buf[PAYLOAD_OFF..PAYLOAD_OFF + RmControl::SIZE])
            .unwrap();
            buf
        };

        let mut gr_entry = std::boxed::Box::new([0u8; 8]);
        gr_entry[0..4].copy_from_slice(&0x14u32.to_le_bytes()); // SM count index
        let mut p16 = std::boxed::Box::new([0u8; 16]);
        p16[0..4].copy_from_slice(&1u32.to_le_bytes());
        p16[8..16].copy_from_slice(&(gr_entry.as_mut_ptr() as u64).to_le_bytes());
        assert!(
            (p16.as_ptr() as u64) < 0x0000_7fff_ffff_0000
                && (gr_entry.as_ptr() as u64) < 0x0000_7fff_ffff_0000
        );

        // Cross-client call must preserve NvAdminIoctlHeader/NvlEscapeHeader, return Ok(TOTAL),
        // and encode OBJECT_NOT_FOUND (0x57) in RmControl.status at PAYLOAD_OFF.
        let mut bad_buf = build_buf(client_b, sub_a, p16.as_mut_ptr() as u64);
        let prefix_before = bad_buf;
        assert_eq!(
            unsafe { crate::admin::handle_admin_rm_control_nvos54(ctx_ptr, &mut bad_buf) },
            Ok(TOTAL)
        );
        assert_eq!(
            &bad_buf[..NvAdminIoctlHeader::SIZE + 0x2c],
            &prefix_before[..NvAdminIoctlHeader::SIZE + 0x2c]
        );
        assert_eq!(
            u32::from_le_bytes(
                bad_buf[NvAdminIoctlHeader::SIZE + 0x2c..NvAdminIoctlHeader::SIZE + 0x30]
                    .try_into()
                    .unwrap()
            ),
            nv_win_abi::wddm::NVL_ESC_STATUS_SUCCESS
        );
        let decoded_bad =
            RmControl::decode(&bad_buf[PAYLOAD_OFF..PAYLOAD_OFF + RmControl::SIZE]).unwrap();
        assert_eq!(decoded_bad.status, NvStatus::OBJECT_NOT_FOUND.0);

        // Owning client succeeds with NV_OK at PAYLOAD_OFF and keeps prefix intact.
        let mut ok_buf = build_buf(client_a, sub_a, p16.as_mut_ptr() as u64);
        let ok_prefix = ok_buf;
        assert_eq!(
            unsafe { crate::admin::handle_admin_rm_control_nvos54(ctx_ptr, &mut ok_buf) },
            Ok(TOTAL)
        );
        assert_eq!(
            &ok_buf[..NvAdminIoctlHeader::SIZE + 0x2c],
            &ok_prefix[..NvAdminIoctlHeader::SIZE + 0x2c]
        );
        let decoded_ok =
            RmControl::decode(&ok_buf[PAYLOAD_OFF..PAYLOAD_OFF + RmControl::SIZE]).unwrap();
        assert_eq!(decoded_ok.status, NvStatus::OK.0);
    });
}

#[test]
fn perf_caps_keep_captured_memory_bandwidth_on_rtx_5090() {
    use nv_win_abi::wddm::QueryAdapterInfoType;

    with_adapter(|ctx| {
        ctx.adapter.identity = None;
        let mut out = [0u8; 0x1c];
        let mut arg = DxgkArgQueryAdapterInfo {
            r#type: QueryAdapterInfoType::AdapterPerfDataCaps as u32,
            _pad0: 0,
            input_data: core::ptr::null_mut(),
            input_data_size: 0,
            _pad1: 0,
            output_data: out.as_mut_ptr().cast(),
            output_data_size: out.len() as u32,
            flags: 0,
            h_kmd_process_handle: core::ptr::null_mut(),
        };
        for (pci, expected) in [
            (0x2d05, 0),
            (0x2b85, 1_792_000_000_000),
            (0, 1_792_000_000_000),
        ] {
            ctx.adapter.pci_device_id = pci;
            let status = unsafe {
                dxgk_ddi_query_adapter_info(core::ptr::from_mut(ctx).cast(), &raw mut arg)
            };
            assert_eq!(status, 0);
            assert_eq!(u64::from_le_bytes(out[..8].try_into().unwrap()), expected);
        }
    });
}

#[test]
fn gpu_version_reports_live_prom_vbios_when_probed() {
    use nv_win_abi::wddm::QueryAdapterInfoType;
    use nv_win_core::gpu::prom_vbios::VbiosVersion;

    with_adapter(|ctx| {
        ctx.adapter.vbios_version = Some(VbiosVersion {
            version: 0x9805_5f00,
            oem_version: 0xc7,
        });
        let mut out = [0u8; 0x80];
        let mut arg = DxgkArgQueryAdapterInfo {
            r#type: QueryAdapterInfoType::GpuVersion as u32,
            _pad0: 0,
            input_data: core::ptr::null_mut(),
            input_data_size: 0,
            _pad1: 0,
            output_data: out.as_mut_ptr().cast(),
            output_data_size: out.len() as u32,
            flags: 0,
            h_kmd_process_handle: core::ptr::null_mut(),
        };
        let st =
            unsafe { dxgk_ddi_query_adapter_info(core::ptr::from_mut(ctx).cast(), &raw mut arg) };
        assert_eq!(st, 0);
        let expected = b"98.05.5F.00.C7";
        for (i, &b) in expected.iter().enumerate() {
            assert_eq!(out[i * 2], b);
            assert_eq!(out[i * 2 + 1], 0);
        }
        assert_eq!(out[expected.len() * 2], 0);
        assert_eq!(out[expected.len() * 2 + 1], 0);
    });
}

#[test]
fn get_pid_info_reports_live_wddm_resident_allocations() {
    use nv_win_abi::wddm::{
        esc_id, NvlEscapeHeader, RmAlloc21, NVL_ESC_CLIENT_SIGNATURE, NVL_ESC_HEADER_BYTES,
        NVL_ESC_SIGNATURE, NVL_ESC_VERSION_1_2,
    };
    use nv_win_abi::{NvStatus, Wire};
    use nv_win_core::rmapi::{pid_info, rm_class};
    use std::vec;

    let alloc = |rm: &mut nv_win_core::rmapi::RmServer,
                 h_root: u32,
                 h_parent: u32,
                 h_new: u32,
                 class: u32|
     -> u32 {
        let mut buf = [0u8; NVL_ESC_HEADER_BYTES + RmAlloc21::SIZE];
        NvlEscapeHeader {
            signature: NVL_ESC_SIGNATURE,
            version: NVL_ESC_VERSION_1_2,
            size: buf.len() as u32,
            client_signature: NVL_ESC_CLIENT_SIGNATURE,
            escape_id: esc_id::RM_ALLOC_NVOS21,
            reserved0: [0; 3],
            context_id: 0,
            reserved1: [0; 3],
        }
        .encode(&mut buf[..NVL_ESC_HEADER_BYTES])
        .unwrap();
        RmAlloc21 {
            h_root,
            h_parent,
            h_new,
            class,
            params: 0,
            status: 0,
            _pad: 0,
        }
        .encode(&mut buf[NVL_ESC_HEADER_BYTES..])
        .unwrap();
        rm.dispatch_nvl_escape(None, &mut buf).unwrap();
        let out = RmAlloc21::decode(&buf[NVL_ESC_HEADER_BYTES..]).unwrap();
        assert_eq!(out.status, NvStatus::OK.0);
        out.h_new
    };

    with_adapter(|ctx| {
        ctx.access.bind();
        let pid = crate::process_exit::current_process() as u32;
        assert_ne!(pid, 0);

        // Allocate an RM client + device + subdevice for the current process.
        let (client, sub) = ctx.rm_server.with_caller(u64::from(pid), |srv| {
            let c = alloc(srv, 0, 0, 0, rm_class::NV01_ROOT_CLIENT);
            let d = alloc(srv, c, c, 0x0080_0001, rm_class::NV01_DEVICE_0);
            let s = alloc(srv, c, d, 0x2080_0001, rm_class::NV20_SUBDEVICE_0);
            (c, s)
        });

        // Verify GET_PIDS reports the live process ID.
        {
            let mut pids = vec![0u8; pid_info::GET_PIDS_PARAMS];
            pids[0..4].copy_from_slice(&0u32.to_le_bytes());
            pids[4..8].copy_from_slice(&rm_class::NV20_SUBDEVICE_0.to_le_bytes());
            let _guard = unsafe { ctx.state_lock.lock_raise_to_dpc() };
            assert_eq!(
                ctx.rm_server.dispatch_control_params(
                    ctx.adapter.identity,
                    client,
                    sub,
                    pid_info::CMD_GET_PIDS,
                    &mut pids,
                ),
                NvStatus::OK
            );
            assert_eq!(u32::from_le_bytes(pids[8..12].try_into().unwrap()), 1);
            assert_eq!(u32::from_le_bytes(pids[12..16].try_into().unwrap()), pid);
        }

        // Register a live WDDM allocation owned by the current process.
        let a = registered_surface(ctx, &mut private_allocation([1; 3]));
        let alloc_bytes = unsafe { (*(a as *const allocation::Backing)).entry.size };
        assert!(alloc_bytes > 0);

        let query_private_vram = |ctx: &mut WddmAdapterContext| -> u64 {
            let mut info = vec![0u8; pid_info::GET_PID_INFO_PARAMS];
            info[0..4].copy_from_slice(&1u32.to_le_bytes());
            info[8..12].copy_from_slice(&pid.to_le_bytes());
            let _guard = unsafe { ctx.state_lock.lock_raise_to_dpc() };
            let st = ctx.rm_server.dispatch_control_params(
                ctx.adapter.identity,
                client,
                sub,
                pid_info::CMD_GET_PID_INFO,
                &mut info,
            );
            assert_eq!(st, NvStatus::OK);
            assert_eq!(u32::from_le_bytes(info[16..20].try_into().unwrap()), 0);
            u64::from_le_bytes(info[24..32].try_into().unwrap())
        };

        // Before residency transfer: not resident yet -> 0 bytes.
        assert_eq!(query_private_vram(ctx), 0);

        // Transfer incoming (resident in VRAM) -> GET_PID_INFO reports exact resident bytes.
        let q: DxgkArgBuildPagingBuffer = unsafe { core::mem::zeroed() };
        let tv_in = DxgkBuildPagingTransferVirtual {
            h_allocation: a,
            allocation_offset_in_bytes: 0,
            transfer_size_in_bytes: alloc_bytes,
            source_virtual_address: 0,
            destination_virtual_address: 0,
            source_page_table: 0,
            transfer_direction: 1, // Incoming
            flags: 0,
            destination_page_table: 0,
        };
        unsafe { allocation::account_transfer(ctx, &q, &tv_in) };
        assert_eq!(ctx.allocations.bytes.current, alloc_bytes);
        assert_eq!(query_private_vram(ctx), alloc_bytes);

        // Evict (Outgoing) -> GET_PID_INFO drops back to 0 bytes.
        let tv_out = DxgkBuildPagingTransferVirtual {
            transfer_direction: 0, // Outgoing
            ..tv_in
        };
        unsafe { allocation::account_transfer(ctx, &q, &tv_out) };
        assert_eq!(ctx.allocations.bytes.current, 0);
        assert_eq!(query_private_vram(ctx), 0);

        // Re-resident, open two allocations on a WDDM device, and retire both while the open
        // handles still retain them: GET_PID_INFO must continue reporting both until destroy_device
        // closes them in insertion order (exercising O(1) tail + head unlink on retired_resident).
        let b = registered_surface(ctx, &mut private_allocation([1; 3]));
        let dev = create_owner_device(from_mut(ctx).cast(), null_mut(), 0).unwrap();
        let mut open_priv_a = [[0u8; 0x24a]; 1];
        let mut open_item_a = open_items(&mut open_priv_a);
        resolve_to(ctx, a, 0);
        assert_eq!(try_open(dev, &mut open_item_a, 0, 0), 0);
        let mut open_priv_b = [[0u8; 0x24a]; 1];
        let mut open_item_b = open_items(&mut open_priv_b);
        resolve_to(ctx, b, 0);
        assert_eq!(try_open(dev, &mut open_item_b, 0, 0), 0);

        let tv_in_b = DxgkBuildPagingTransferVirtual {
            h_allocation: b,
            ..tv_in
        };
        unsafe {
            allocation::account_transfer(ctx, &q, &tv_in);
            allocation::account_transfer(ctx, &q, &tv_in_b);
        }
        assert_eq!(query_private_vram(ctx), alloc_bytes * 2);

        unsafe {
            allocation::retire(ctx, a);
            allocation::retire(ctx, b);
        }
        assert_eq!(ctx.allocations.count, 0);
        assert_eq!(ctx.allocations.bytes.current, alloc_bytes * 2);
        assert_eq!(query_private_vram(ctx), alloc_bytes * 2);

        // Destroying the device closes both open handles and drops resident bytes to 0.
        assert_eq!(unsafe { dxgk_ddi_destroy_device(dev) }, 0);
        assert_eq!(ctx.allocations.bytes.current, 0);
        assert_eq!(query_private_vram(ctx), 0);

        unsafe { allocation::drain(ctx) };
        assert_eq!(query_private_vram(ctx), 0);
        assert_eq!((ctx.allocations.count, crate::host::pool_balance()), (0, 0));
    });
}

#[test]
fn admin_rm_control_forwards_flat_0073_and_blocks_pointer_0073() {
    use crate::dma::{DmaAllocation, DEFAULT_DMA_MAX_PHYS};
    use nv_win_abi::wddm::{
        esc_id, NvAdminIoctlHeader, NvlEscapeHeader, PciResourceBar, RmAlloc21,
        NVL_ESC_CLIENT_SIGNATURE, NVL_ESC_HEADER_BYTES, NVL_ESC_SIGNATURE, NVL_ESC_STATUS_SUCCESS,
        NVL_ESC_VERSION_1_2,
    };
    use nv_win_abi::{NvStatus, RmControl, Wire};
    use nv_win_core::gpu::gsp_rpc::{
        func, pack_message_620, RmAllocHeader, RpcHeader, MSG_PAGE_BYTES, NVDM_TYPE_RM_RPC,
        NV_PGSP_QUEUE_TAIL_0, RM_ALLOC_HEADER_BYTES, RM_CONTROL_HEADER_BYTES,
    };
    use nv_win_core::rmapi::{rm_class, RmServer};

    let alloc = |rm: &mut RmServer, h_root: u32, h_parent: u32, h_new: u32, class: u32| -> u32 {
        let mut buf = [0u8; NVL_ESC_HEADER_BYTES + RmAlloc21::SIZE];
        NvlEscapeHeader {
            signature: NVL_ESC_SIGNATURE,
            version: NVL_ESC_VERSION_1_2,
            size: buf.len() as u32,
            client_signature: NVL_ESC_CLIENT_SIGNATURE,
            escape_id: esc_id::RM_ALLOC_NVOS21,
            reserved0: [0; 3],
            context_id: 0,
            reserved1: [0; 3],
        }
        .encode(&mut buf[..NVL_ESC_HEADER_BYTES])
        .unwrap();
        RmAlloc21 {
            h_root,
            h_parent,
            h_new,
            class,
            params: 0,
            status: 0,
            _pad: 0,
        }
        .encode(&mut buf[NVL_ESC_HEADER_BYTES..])
        .unwrap();
        rm.dispatch_nvl_escape(None, &mut buf).unwrap();
        let out = RmAlloc21::decode(&buf[NVL_ESC_HEADER_BYTES..]).unwrap();
        assert_eq!(out.status, NvStatus::OK.0);
        out.h_new
    };

    with_adapter(|ctx| {
        ctx.bar0_map = unsafe {
            MappedBar0::map(PciResourceBar {
                bar_index: 0,
                flags: 0,
                physical_address: 0x1000,
                size: 0x112000,
            })
        }
        .unwrap();
        ctx.gsp_session = unsafe { GspRuntimeSession::alloc_uninit() };
        assert!(!ctx.gsp_session.is_null());
        let gsp = unsafe { &mut *ctx.gsp_session };
        gsp.shm_dma = unsafe {
            DmaAllocation::alloc_coherent(gsp.queues.total_bytes() as usize, DEFAULT_DMA_MAX_PHYS)
        };
        assert!(gsp.shm_dma.is_some());
        gsp.ready = true;
        gsp.static_info.internal_client = 0xc1d0_0001;
        gsp.static_info.internal_device = 0x0080_0001;
        gsp.internal_subdevice = 0x2080_0001;

        let client = alloc(&mut ctx.rm_server, 0, 0, 0, rm_class::NV01_ROOT_CLIENT);
        let dev = alloc(
            &mut ctx.rm_server,
            client,
            client,
            0x0080_0001,
            rm_class::NV01_DEVICE_0,
        );
        let disp = alloc(&mut ctx.rm_server, client, dev, 0x0073_0009, 0x0073);

        // Pre-populate GSP replies for lazy NV04_DISPLAY_COMMON alloc (seq 0) and
        // NV0073_CTRL_CMD_SYSTEM_GET_NUM_HEADS (0x0073_0102, seq 1).
        {
            let mut body = [0u8; RM_ALLOC_HEADER_BYTES];
            RmAllocHeader {
                client: 0xc1d0_0001,
                parent: 0x0080_0001,
                object: GspRuntimeSession::INTERNAL_DISP_COMMON_HANDLE,
                class: GspRuntimeSession::INTERNAL_DISP_COMMON_CLASS,
                status: 0,
                params_size: 0,
            }
            .encode(&[], &mut body)
            .unwrap();
            let mut rpc = RpcHeader::request(func::GSP_RM_ALLOC, body.len() as u32, 0, 0);
            rpc.rpc_result = 0;
            let mut page = [0u8; MSG_PAGE_BYTES];
            pack_message_620(&mut page, NVDM_TYPE_RM_RPC, &rpc, &body, false, None).unwrap();
            let off = gsp.queues.msgq_entry(0) as usize;
            let mem = unsafe { gsp.shm_dma.as_mut().unwrap().as_bytes_mut() };
            mem[off..off + MSG_PAGE_BYTES].copy_from_slice(&page);
        }
        {
            let total = RM_CONTROL_HEADER_BYTES + 12;
            let mut body = std::vec![0u8; total];
            for (i, v) in [
                0xc1d0_0001u32,
                GspRuntimeSession::INTERNAL_DISP_COMMON_HANDLE,
                0x0073_0102,
                0,
                12,
                0,
                0,
                0,
                0,
                0,
            ]
            .into_iter()
            .enumerate()
            {
                body[4 * i..4 * i + 4].copy_from_slice(&v.to_le_bytes());
            }
            body[RM_CONTROL_HEADER_BYTES + 8..RM_CONTROL_HEADER_BYTES + 12]
                .copy_from_slice(&4u32.to_le_bytes());
            let mut rpc = RpcHeader::request(func::GSP_RM_CONTROL, total as u32, 1, 0);
            rpc.rpc_result = 0;
            let mut page = [0u8; MSG_PAGE_BYTES];
            pack_message_620(&mut page, NVDM_TYPE_RM_RPC, &rpc, &body, false, None).unwrap();
            let off = gsp.queues.msgq_entry(1) as usize;
            let mem = unsafe { gsp.shm_dma.as_mut().unwrap().as_bytes_mut() };
            mem[off..off + MSG_PAGE_BYTES].copy_from_slice(&page);
        }
        ctx.bar0_map.write32(NV_PGSP_QUEUE_TAIL_0, 2);

        const ESC_LEN: usize = NVL_ESC_HEADER_BYTES + RmControl::SIZE;
        const PAYLOAD_OFF: usize = NvAdminIoctlHeader::SIZE + NVL_ESC_HEADER_BYTES;
        const TOTAL: usize = NvAdminIoctlHeader::SIZE + ESC_LEN;
        let build_buf = |cmd: u32, params_ptr: u64, params_size: u32| -> [u8; TOTAL] {
            let mut buf = [0u8; TOTAL];
            NvAdminIoctlHeader {
                adapter_id: 0,
                flags: 0,
                escape_size: ESC_LEN as u32,
            }
            .encode(&mut buf[..NvAdminIoctlHeader::SIZE])
            .unwrap();
            NvlEscapeHeader {
                signature: NVL_ESC_SIGNATURE,
                version: NVL_ESC_VERSION_1_2,
                size: ESC_LEN as u32,
                client_signature: NVL_ESC_CLIENT_SIGNATURE,
                escape_id: esc_id::RM_CONTROL,
                reserved0: [0; 3],
                context_id: 0,
                reserved1: [0; 3],
            }
            .encode(&mut buf[NvAdminIoctlHeader::SIZE..PAYLOAD_OFF])
            .unwrap();
            RmControl {
                h_client: client,
                h_object: disp,
                cmd,
                flags: 0,
                params: params_ptr,
                params_size,
                status: 0x1234_5678,
            }
            .encode(&mut buf[PAYLOAD_OFF..PAYLOAD_OFF + RmControl::SIZE])
            .unwrap();
            buf
        };

        let ctx_ptr = core::ptr::from_mut(ctx);
        // Flat 0x0073_0102 routes through NvAdminDevice -> lazy NV04_DISPLAY_COMMON alloc -> GSP.
        let mut heads = std::boxed::Box::new([0u8; 12]);
        assert!((heads.as_ptr() as u64) < 0x0000_7fff_ffff_0000);
        let mut ok_buf = build_buf(0x0073_0102, heads.as_mut_ptr() as u64, 12);
        assert_eq!(
            unsafe { crate::admin::handle_admin_rm_control_nvos54(ctx_ptr, &mut ok_buf) },
            Ok(TOTAL)
        );
        assert_eq!(
            u32::from_le_bytes(
                ok_buf[NvAdminIoctlHeader::SIZE + 0x2c..NvAdminIoctlHeader::SIZE + 0x30]
                    .try_into()
                    .unwrap()
            ),
            NVL_ESC_STATUS_SUCCESS
        );
        let decoded_ok =
            RmControl::decode(&ok_buf[PAYLOAD_OFF..PAYLOAD_OFF + RmControl::SIZE]).unwrap();
        assert_eq!(decoded_ok.status, NvStatus::OK.0);
        assert_eq!(u32::from_le_bytes(heads[8..12].try_into().unwrap()), 4);
        assert_eq!(unsafe { (*ctx.gsp_session).rpc_seq }, 2);

        // Pointer-bearing 0x0073_0120 must remain excluded by forwards_flat and send zero GSP RPCs.
        let mut acpi = std::boxed::Box::new([0u8; 16]);
        assert!((acpi.as_ptr() as u64) < 0x0000_7fff_ffff_0000);
        let mut ptr_buf = build_buf(0x0073_0120, acpi.as_mut_ptr() as u64, 16);
        assert_eq!(
            unsafe { crate::admin::handle_admin_rm_control_nvos54(ctx_ptr, &mut ptr_buf) },
            Ok(TOTAL)
        );
        let decoded_ptr =
            RmControl::decode(&ptr_buf[PAYLOAD_OFF..PAYLOAD_OFF + RmControl::SIZE]).unwrap();
        assert_eq!(decoded_ptr.status, NvStatus::NOT_SUPPORTED.0);
        assert_eq!(unsafe { (*ctx.gsp_session).rpc_seq }, 2);

        // Host-side 0x0080_1402 (HOST_GET_CAPS_V2) must stay local on both admin RM control
        // and GspRuntimeSession::dispatch_escape (zero GSP RPCs forwarded).
        let mut host_caps = std::boxed::Box::new([0u8; 32]);
        assert!((host_caps.as_ptr() as u64) < 0x0000_7fff_ffff_0000);
        let mut host_admin_buf = build_buf(0x0080_1402, host_caps.as_mut_ptr() as u64, 32);
        RmControl {
            h_client: client,
            h_object: dev,
            cmd: 0x0080_1402,
            flags: 0,
            params: host_caps.as_mut_ptr() as u64,
            params_size: 32,
            status: 0x1234_5678,
        }
        .encode(&mut host_admin_buf[PAYLOAD_OFF..PAYLOAD_OFF + RmControl::SIZE])
        .unwrap();
        assert_eq!(
            unsafe { crate::admin::handle_admin_rm_control_nvos54(ctx_ptr, &mut host_admin_buf) },
            Ok(TOTAL)
        );
        assert_eq!(unsafe { (*ctx.gsp_session).rpc_seq }, 2);

        // Same host-side 0x0080_1402 through GspRuntimeSession::dispatch_escape (RM_CONTROL_INLINE).
        const INLINE_LEN: usize =
            NVL_ESC_HEADER_BYTES + nv_win_abi::wddm::RmControlInlineHeader::SIZE + 32;
        let mut inline_esc = [0u8; INLINE_LEN];
        NvlEscapeHeader {
            signature: NVL_ESC_SIGNATURE,
            version: NVL_ESC_VERSION_1_2,
            size: INLINE_LEN as u32,
            client_signature: NVL_ESC_CLIENT_SIGNATURE,
            escape_id: esc_id::RM_CONTROL_INLINE,
            reserved0: [0; 3],
            context_id: 0,
            reserved1: [0; 3],
        }
        .encode(&mut inline_esc[..NVL_ESC_HEADER_BYTES])
        .unwrap();
        nv_win_abi::wddm::RmControlInlineHeader {
            h_client: client,
            h_object: dev,
            cmd: 0x0080_1402,
            params_size: 32,
            status: 0x1234_5678,
        }
        .encode(
            &mut inline_esc[NVL_ESC_HEADER_BYTES
                ..NVL_ESC_HEADER_BYTES + nv_win_abi::wddm::RmControlInlineHeader::SIZE],
        )
        .unwrap();
        let mut bar0 = unsafe { MappedBar0::registers(&raw const ctx.bar0_map) };
        assert_eq!(
            unsafe {
                (*ctx.gsp_session).dispatch_escape(
                    &mut bar0,
                    &mut ctx.rm_server,
                    None,
                    &mut inline_esc,
                )
            },
            Ok(INLINE_LEN)
        );
        assert_eq!(unsafe { (*ctx.gsp_session).rpc_seq }, 2);

        unsafe {
            GspRuntimeSession::destroy(ctx.gsp_session);
            ctx.gsp_session = core::ptr::null_mut();
            ctx.bar0_map.unmap();
        }
    });
}

#[test]
fn admin_rm_control_zbc_clear_9096_forwards_live() {
    use crate::dma::{DmaAllocation, DEFAULT_DMA_MAX_PHYS};
    use crate::pci::MappedBar0;
    use nv_win_abi::wddm::{
        esc_id, NvAdminIoctlHeader, NvlEscapeHeader, PciResourceBar, NVL_ESC_CLIENT_SIGNATURE,
        NVL_ESC_HEADER_BYTES, NVL_ESC_SIGNATURE, NVL_ESC_STATUS_SUCCESS, NVL_ESC_VERSION_1_2,
    };
    use nv_win_abi::{NvStatus, RmControl, Wire};
    use nv_win_core::gpu::gsp_rpc::{
        func, pack_message_620, RmAllocHeader, RpcHeader, MSG_PAGE_BYTES, NVDM_TYPE_RM_RPC,
        NV_PGSP_QUEUE_TAIL_0, RM_ALLOC_HEADER_BYTES, RM_CONTROL_HEADER_BYTES,
    };

    with_adapter(|ctx| {
        ctx.bar0_map = unsafe {
            MappedBar0::map(PciResourceBar {
                bar_index: 0,
                flags: 0,
                physical_address: 0x1000,
                size: 0x112000,
            })
        }
        .unwrap();
        let gsp_ptr = unsafe { GspRuntimeSession::alloc_uninit() };
        assert!(!gsp_ptr.is_null());
        let gsp = unsafe { &mut *gsp_ptr };
        gsp.shm_dma = unsafe {
            DmaAllocation::alloc_coherent(gsp.queues.total_bytes() as usize, DEFAULT_DMA_MAX_PHYS)
        };
        assert!(gsp.shm_dma.is_some());
        gsp.ready = true;
        gsp.static_info.internal_client = 0xc1d0_0001;
        gsp.static_info.internal_device = 0x0080_0001;
        gsp.internal_subdevice = 0x2080_0001;
        ctx.gsp_session = gsp_ptr;

        // Pre-populate GSP replies for lazy GF100_ZBC_CLEAR alloc (seq 0) and
        // NV9096_CTRL_CMD_GET_ZBC_CLEAR_TABLE_SIZE (0x9096_0106, seq 1).
        {
            let mut body = [0u8; RM_ALLOC_HEADER_BYTES];
            RmAllocHeader {
                client: 0xc1d0_0001,
                parent: 0x2080_0001,
                object: GspRuntimeSession::INTERNAL_ZBC_CLEAR_HANDLE,
                class: GspRuntimeSession::INTERNAL_ZBC_CLEAR_CLASS,
                status: 0,
                params_size: 0,
            }
            .encode(&[], &mut body)
            .unwrap();
            let mut rpc = RpcHeader::request(func::GSP_RM_ALLOC, body.len() as u32, 0, 0);
            rpc.rpc_result = 0;
            let mut page = [0u8; MSG_PAGE_BYTES];
            pack_message_620(&mut page, NVDM_TYPE_RM_RPC, &rpc, &body, false, None).unwrap();
            let off = gsp.queues.msgq_entry(0) as usize;
            let mem = unsafe { gsp.shm_dma.as_mut().unwrap().as_bytes_mut() };
            mem[off..off + MSG_PAGE_BYTES].copy_from_slice(&page);
        }
        {
            let total = RM_CONTROL_HEADER_BYTES + 12;
            let mut body = std::vec![0u8; total];
            for (i, v) in [
                0xc1d0_0001u32,
                GspRuntimeSession::INTERNAL_ZBC_CLEAR_HANDLE,
                0x9096_0106,
                0,
                12,
                0,
                0,
                0,
                0,
                0,
            ]
            .into_iter()
            .enumerate()
            {
                body[4 * i..4 * i + 4].copy_from_slice(&v.to_le_bytes());
            }
            body[RM_CONTROL_HEADER_BYTES..RM_CONTROL_HEADER_BYTES + 4]
                .copy_from_slice(&1u32.to_le_bytes());
            body[RM_CONTROL_HEADER_BYTES + 4..RM_CONTROL_HEADER_BYTES + 8]
                .copy_from_slice(&30u32.to_le_bytes());
            body[RM_CONTROL_HEADER_BYTES + 8..RM_CONTROL_HEADER_BYTES + 12]
                .copy_from_slice(&1u32.to_le_bytes());
            let mut rpc = RpcHeader::request(func::GSP_RM_CONTROL, total as u32, 1, 0);
            rpc.rpc_result = 0;
            let mut page = [0u8; MSG_PAGE_BYTES];
            pack_message_620(&mut page, NVDM_TYPE_RM_RPC, &rpc, &body, false, None).unwrap();
            let off = gsp.queues.msgq_entry(1) as usize;
            let mem = unsafe { gsp.shm_dma.as_mut().unwrap().as_bytes_mut() };
            mem[off..off + MSG_PAGE_BYTES].copy_from_slice(&page);
        }
        ctx.bar0_map.write32(NV_PGSP_QUEUE_TAIL_0, 2);

        const ESC_LEN: usize = NVL_ESC_HEADER_BYTES + RmControl::SIZE;
        const PAYLOAD_OFF: usize = NvAdminIoctlHeader::SIZE + NVL_ESC_HEADER_BYTES;
        const TOTAL: usize = NvAdminIoctlHeader::SIZE + ESC_LEN;
        let mut zbc_size = std::boxed::Box::new([0u8; 12]);
        zbc_size[8..12].copy_from_slice(&1u32.to_le_bytes());
        assert!((zbc_size.as_ptr() as u64) < 0x0000_7fff_ffff_0000);

        let mut buf = [0u8; TOTAL];
        NvAdminIoctlHeader {
            adapter_id: 0,
            flags: 0,
            escape_size: ESC_LEN as u32,
        }
        .encode(&mut buf[..NvAdminIoctlHeader::SIZE])
        .unwrap();
        NvlEscapeHeader {
            signature: NVL_ESC_SIGNATURE,
            version: NVL_ESC_VERSION_1_2,
            size: ESC_LEN as u32,
            client_signature: NVL_ESC_CLIENT_SIGNATURE,
            escape_id: esc_id::RM_CONTROL,
            reserved0: [0; 3],
            context_id: 0,
            reserved1: [0; 3],
        }
        .encode(&mut buf[NvAdminIoctlHeader::SIZE..PAYLOAD_OFF])
        .unwrap();
        RmControl {
            h_client: 0xff02_0010,
            h_object: 0xff1f_e002,
            cmd: 0x9096_0106,
            flags: 0,
            params: zbc_size.as_mut_ptr() as u64,
            params_size: 12,
            status: 0x1234_5678,
        }
        .encode(&mut buf[PAYLOAD_OFF..PAYLOAD_OFF + RmControl::SIZE])
        .unwrap();

        let ctx_ptr = core::ptr::from_mut(ctx);
        assert_eq!(
            unsafe { crate::admin::handle_admin_rm_control_nvos54(ctx_ptr, &mut buf) },
            Ok(TOTAL)
        );
        assert_eq!(
            u32::from_le_bytes(
                buf[NvAdminIoctlHeader::SIZE + 0x2c..NvAdminIoctlHeader::SIZE + 0x30]
                    .try_into()
                    .unwrap()
            ),
            NVL_ESC_STATUS_SUCCESS
        );
        let decoded = RmControl::decode(&buf[PAYLOAD_OFF..PAYLOAD_OFF + RmControl::SIZE]).unwrap();
        assert_eq!(decoded.status, NvStatus::OK.0);
        assert_eq!(u32::from_le_bytes(zbc_size[0..4].try_into().unwrap()), 1);
        assert_eq!(u32::from_le_bytes(zbc_size[4..8].try_into().unwrap()), 30);
        assert_eq!(unsafe { (*ctx.gsp_session).rpc_seq }, 2);

        unsafe {
            GspRuntimeSession::destroy(ctx.gsp_session);
            ctx.gsp_session = core::ptr::null_mut();
            ctx.bar0_map.unmap();
        }
    });
}

#[test]
fn admin_rm_control_nv40_i2c_402c_port_info_and_finn_transaction() {
    use crate::dma::{DmaAllocation, DEFAULT_DMA_MAX_PHYS};
    use crate::pci::MappedBar0;
    use nv_win_abi::wddm::{
        esc_id, NvAdminIoctlHeader, NvlEscapeHeader, PciResourceBar, RmAlloc21,
        NVL_ESC_CLIENT_SIGNATURE, NVL_ESC_HEADER_BYTES, NVL_ESC_SIGNATURE, NVL_ESC_STATUS_SUCCESS,
        NVL_ESC_VERSION_1_2,
    };
    use nv_win_abi::{NvStatus, RmControl, Wire};
    use nv_win_core::gpu::gsp_rpc::{
        func, pack_message_620, RmAllocHeader, RpcHeader, MSG_PAGE_BYTES, NVDM_TYPE_RM_RPC,
        NV_PGSP_QUEUE_TAIL_0, RM_ALLOC_HEADER_BYTES, RM_CONTROL_HEADER_BYTES,
    };
    use nv_win_core::gpu::hwmon_12vhpwr as i2c;
    use nv_win_core::rmapi::rm_class;

    let alloc = |rm: &mut nv_win_core::rmapi::RmServer,
                 h_root: u32,
                 h_parent: u32,
                 h_new: u32,
                 class: u32|
     -> u32 {
        let mut buf = [0u8; NVL_ESC_HEADER_BYTES + RmAlloc21::SIZE];
        NvlEscapeHeader {
            signature: NVL_ESC_SIGNATURE,
            version: NVL_ESC_VERSION_1_2,
            size: buf.len() as u32,
            client_signature: NVL_ESC_CLIENT_SIGNATURE,
            escape_id: esc_id::RM_ALLOC_NVOS21,
            reserved0: [0; 3],
            context_id: 0,
            reserved1: [0; 3],
        }
        .encode(&mut buf[..NVL_ESC_HEADER_BYTES])
        .unwrap();
        RmAlloc21 {
            h_root,
            h_parent,
            h_new,
            class,
            params: 0,
            status: 0,
            _pad: 0,
        }
        .encode(&mut buf[NVL_ESC_HEADER_BYTES..])
        .unwrap();
        rm.dispatch_nvl_escape(None, &mut buf).unwrap();
        let out = RmAlloc21::decode(&buf[NVL_ESC_HEADER_BYTES..]).unwrap();
        assert_eq!(out.status, NvStatus::OK.0);
        out.h_new
    };

    with_adapter(|ctx| {
        ctx.bar0_map = unsafe {
            MappedBar0::map(PciResourceBar {
                bar_index: 0,
                flags: 0,
                physical_address: 0x1000,
                size: 0x112000,
            })
        }
        .unwrap();
        let gsp_ptr = unsafe { GspRuntimeSession::alloc_uninit() };
        assert!(!gsp_ptr.is_null());
        let gsp = unsafe { &mut *gsp_ptr };
        gsp.shm_dma = unsafe {
            DmaAllocation::alloc_coherent(gsp.queues.total_bytes() as usize, DEFAULT_DMA_MAX_PHYS)
        };
        assert!(gsp.shm_dma.is_some());
        gsp.ready = true;
        gsp.static_info.internal_client = 0xc1d0_0001;
        gsp.static_info.internal_device = 0x0080_0001;
        gsp.internal_subdevice = 0x2080_0001;
        ctx.gsp_session = gsp_ptr;

        let client = alloc(&mut ctx.rm_server, 0, 0, 0, rm_class::NV01_ROOT_CLIENT);
        let dev = alloc(
            &mut ctx.rm_server,
            client,
            client,
            0x0080_0001,
            rm_class::NV01_DEVICE_0,
        );
        let subdev = alloc(
            &mut ctx.rm_server,
            client,
            dev,
            0x2080_0001,
            rm_class::NV20_SUBDEVICE_0,
        );
        let i2c_obj = alloc(&mut ctx.rm_server, client, subdev, 0x402c_0009, 0x402c);

        let stock_ports: [u8; 16] = [
            0x01, 0x11, 0x01, 0x17, 0x17, 0x17, 0x17, 0x01, 0x01, 0x00, 0x00, 0x00, 0x00, 0x00,
            0x00, 0x10,
        ];
        let expected_24: [u8; 24] = [
            0x2f, 0x44, 0x16, 0xa8, 0x2f, 0x3a, 0x17, 0x0c, 0x2f, 0x30, 0x17, 0x70, 0x2f, 0x26,
            0x17, 0xd4, 0x2f, 0x1c, 0x18, 0x38, 0x2f, 0x12, 0x18, 0x9c,
        ];
        let mut finn_reply = [0u8; i2c::FINN_I2C_BUFFER_24_BYTES];
        let reply_req = i2c::I2cBufferRwRequest {
            port_id: 3,
            flags: 0,
            device_address: 0x56,
            write: true,
            war_flags: 0,
            register_address: 0x80,
            message_length: 24,
            message_ptr: 1,
        };
        assert_eq!(
            i2c::encode_i2c_buffer_rw_finn(&reply_req, Some(&expected_24), &mut finn_reply),
            Some(i2c::FINN_I2C_BUFFER_24_BYTES)
        );

        let push_msg =
            |gsp: &mut GspRuntimeSession, slot: u32, func_id: u32, seq: u32, body: &[u8]| {
                let mut rpc = RpcHeader::request(func_id, body.len() as u32, seq, 0);
                rpc.rpc_result = 0;
                let mut page = [0u8; MSG_PAGE_BYTES];
                pack_message_620(&mut page, NVDM_TYPE_RM_RPC, &rpc, body, false, None).unwrap();
                let off = gsp.queues.msgq_entry(slot) as usize;
                let mem = unsafe { gsp.shm_dma.as_mut().unwrap().as_bytes_mut() };
                mem[off..off + MSG_PAGE_BYTES].copy_from_slice(&page);
            };
        let make_ctrl = |cmd: u32, status: u32, flags: u32, payload: &[u8]| -> std::vec::Vec<u8> {
            let mut body = std::vec![0u8; RM_CONTROL_HEADER_BYTES + payload.len()];
            for (i, v) in [
                0xc1d0_0001u32,
                GspRuntimeSession::INTERNAL_I2C_HANDLE,
                cmd,
                status,
                payload.len() as u32,
                flags,
                0,
                0,
                0,
                0,
            ]
            .into_iter()
            .enumerate()
            {
                body[4 * i..4 * i + 4].copy_from_slice(&v.to_le_bytes());
            }
            body[RM_CONTROL_HEADER_BYTES..].copy_from_slice(payload);
            body
        };

        let mut alloc_body = [0u8; RM_ALLOC_HEADER_BYTES];
        RmAllocHeader {
            client: 0xc1d0_0001,
            parent: 0x2080_0001,
            object: GspRuntimeSession::INTERNAL_I2C_HANDLE,
            class: GspRuntimeSession::INTERNAL_I2C_CLASS,
            status: 0,
            params_size: 0,
        }
        .encode(&[], &mut alloc_body)
        .unwrap();
        push_msg(gsp, 0, func::GSP_RM_ALLOC, 0, &alloc_body);
        push_msg(
            gsp,
            1,
            func::GSP_RM_CONTROL,
            1,
            &make_ctrl(i2c::CMD_I2C_GET_PORT_INFO, 0, 0, &stock_ports),
        );
        push_msg(
            gsp,
            2,
            func::GSP_RM_CONTROL,
            2,
            &make_ctrl(
                i2c::CMD_I2C_TRANSACTION,
                0,
                i2c::RM_CONTROL_FLAG_SERIALIZED,
                &finn_reply,
            ),
        );
        push_msg(
            gsp,
            3,
            func::GSP_RM_CONTROL,
            3,
            &make_ctrl(
                i2c::CMD_I2C_TRANSACTION,
                0x14,
                i2c::RM_CONTROL_FLAG_SERIALIZED,
                &[],
            ),
        );
        ctx.bar0_map.write32(NV_PGSP_QUEUE_TAIL_0, 4);

        const ESC_LEN: usize = NVL_ESC_HEADER_BYTES + RmControl::SIZE;
        const PAYLOAD_OFF: usize = NvAdminIoctlHeader::SIZE + NVL_ESC_HEADER_BYTES;
        const TOTAL: usize = NvAdminIoctlHeader::SIZE + ESC_LEN;
        let build_buf =
            |h_client: u32, h_object: u32, cmd: u32, ptr: u64, size: u32| -> [u8; TOTAL] {
                let mut buf = [0u8; TOTAL];
                NvAdminIoctlHeader {
                    adapter_id: 0,
                    flags: 0,
                    escape_size: ESC_LEN as u32,
                }
                .encode(&mut buf[..NvAdminIoctlHeader::SIZE])
                .unwrap();
                NvlEscapeHeader {
                    signature: NVL_ESC_SIGNATURE,
                    version: NVL_ESC_VERSION_1_2,
                    size: ESC_LEN as u32,
                    client_signature: NVL_ESC_CLIENT_SIGNATURE,
                    escape_id: esc_id::RM_CONTROL,
                    reserved0: [0; 3],
                    context_id: 0,
                    reserved1: [0; 3],
                }
                .encode(&mut buf[NvAdminIoctlHeader::SIZE..PAYLOAD_OFF])
                .unwrap();
                RmControl {
                    h_client,
                    h_object,
                    cmd,
                    flags: 0,
                    params: ptr,
                    params_size: size,
                    status: 0x1234_5678,
                }
                .encode(&mut buf[PAYLOAD_OFF..PAYLOAD_OFF + RmControl::SIZE])
                .unwrap();
                buf
            };

        let ctx_ptr = core::ptr::from_mut(ctx);

        // 1. Flat 0x402c_0101 returns RTX 5090 port info via lazy NV40_I2C alloc.
        let mut ports_out = std::boxed::Box::new([0u8; 16]);
        let mut port_buf = build_buf(
            client,
            i2c_obj,
            i2c::CMD_I2C_GET_PORT_INFO,
            ports_out.as_mut_ptr() as u64,
            16,
        );
        assert_eq!(
            unsafe { crate::admin::handle_admin_rm_control_nvos54(ctx_ptr, &mut port_buf) },
            Ok(TOTAL)
        );
        assert_eq!(
            u32::from_le_bytes(
                port_buf[NvAdminIoctlHeader::SIZE + 0x2c..NvAdminIoctlHeader::SIZE + 0x30]
                    .try_into()
                    .unwrap()
            ),
            NVL_ESC_STATUS_SUCCESS
        );
        assert_eq!(
            RmControl::decode(&port_buf[PAYLOAD_OFF..PAYLOAD_OFF + RmControl::SIZE])
                .unwrap()
                .status,
            NvStatus::OK.0
        );
        assert_eq!(*ports_out, stock_ports);
        assert_eq!(unsafe { (*ctx.gsp_session).rpc_seq }, 2);

        // 2. Pointer-bearing 0x402c_0105 read marshals pMessage at PASSIVE_LEVEL via FINN.
        let mut read_dst = std::boxed::Box::new([0u8; 24]);
        let mut tx_params =
            std::boxed::Box::new([0u8; i2c::NV402C_CTRL_I2C_TRANSACTION_PARAMS_BYTES]);
        tx_params[0x00] = 3;
        tx_params[0x08..0x0a].copy_from_slice(&0x0056u16.to_le_bytes());
        tx_params[0x0c..0x10].copy_from_slice(&i2c::I2C_TRANS_TYPE_BUFFER_RW.to_le_bytes());
        tx_params[0x10] = 0;
        tx_params[0x18] = 0x80;
        tx_params[0x1c..0x20].copy_from_slice(&24u32.to_le_bytes());
        tx_params[0x20..0x28].copy_from_slice(&(read_dst.as_mut_ptr() as u64).to_le_bytes());
        let mut tx_buf = build_buf(
            client,
            i2c_obj,
            i2c::CMD_I2C_TRANSACTION,
            tx_params.as_mut_ptr() as u64,
            i2c::NV402C_CTRL_I2C_TRANSACTION_PARAMS_BYTES as u32,
        );
        assert_eq!(
            unsafe { crate::admin::handle_admin_rm_control_nvos54(ctx_ptr, &mut tx_buf) },
            Ok(TOTAL)
        );
        assert_eq!(
            RmControl::decode(&tx_buf[PAYLOAD_OFF..PAYLOAD_OFF + RmControl::SIZE])
                .unwrap()
                .status,
            NvStatus::OK.0
        );
        assert_eq!(*read_dst, expected_24);
        assert_eq!(unsafe { (*ctx.gsp_session).rpc_seq }, 3);

        // 3. On I2C error 0x14, user pMessage buffer stays untouched.
        read_dst.fill(0x5a);
        let mut err_buf = build_buf(
            client,
            i2c_obj,
            i2c::CMD_I2C_TRANSACTION,
            tx_params.as_mut_ptr() as u64,
            i2c::NV402C_CTRL_I2C_TRANSACTION_PARAMS_BYTES as u32,
        );
        assert_eq!(
            unsafe { crate::admin::handle_admin_rm_control_nvos54(ctx_ptr, &mut err_buf) },
            Ok(TOTAL)
        );
        assert_eq!(
            RmControl::decode(&err_buf[PAYLOAD_OFF..PAYLOAD_OFF + RmControl::SIZE])
                .unwrap()
                .status,
            0x14
        );
        assert_eq!(*read_dst, [0x5au8; 24]);
        assert_eq!(unsafe { (*ctx.gsp_session).rpc_seq }, 4);

        // 4. Bogus handle fails with OBJECT_NOT_FOUND (0x57) before touching GSP-RM.
        let mut bad_buf = build_buf(
            client,
            0xdead_beef,
            i2c::CMD_I2C_TRANSACTION,
            tx_params.as_mut_ptr() as u64,
            i2c::NV402C_CTRL_I2C_TRANSACTION_PARAMS_BYTES as u32,
        );
        assert_eq!(
            unsafe { crate::admin::handle_admin_rm_control_nvos54(ctx_ptr, &mut bad_buf) },
            Ok(TOTAL)
        );
        assert_eq!(
            RmControl::decode(&bad_buf[PAYLOAD_OFF..PAYLOAD_OFF + RmControl::SIZE])
                .unwrap()
                .status,
            NvStatus::OBJECT_NOT_FOUND.0
        );
        assert_eq!(unsafe { (*ctx.gsp_session).rpc_seq }, 4);

        // 5. DxgkDdiEscape inline (0x0500_002b) and out-of-line (0x0500_0024) paths.
        {
            use nv_win_abi::wddm::RmControlInlineHeader;
            // Push one more OK reply for slot 4 (seq 4) and one for slot 5 (seq 5).
            push_msg(
                unsafe { &mut *ctx.gsp_session },
                4,
                func::GSP_RM_CONTROL,
                4,
                &make_ctrl(
                    i2c::CMD_I2C_TRANSACTION,
                    0,
                    i2c::RM_CONTROL_FLAG_SERIALIZED,
                    &finn_reply,
                ),
            );
            push_msg(
                unsafe { &mut *ctx.gsp_session },
                5,
                func::GSP_RM_CONTROL,
                5,
                &make_ctrl(
                    i2c::CMD_I2C_TRANSACTION,
                    0,
                    i2c::RM_CONTROL_FLAG_SERIALIZED,
                    &finn_reply,
                ),
            );
            ctx.bar0_map.write32(NV_PGSP_QUEUE_TAIL_0, 6);

            read_dst.fill(0);
            const INLINE_LEN: usize = NVL_ESC_HEADER_BYTES
                + RmControlInlineHeader::SIZE
                + i2c::NV402C_CTRL_I2C_TRANSACTION_PARAMS_BYTES;
            let mut inline_buf = [0u8; INLINE_LEN];
            NvlEscapeHeader {
                signature: NVL_ESC_SIGNATURE,
                version: NVL_ESC_VERSION_1_2,
                size: INLINE_LEN as u32,
                client_signature: NVL_ESC_CLIENT_SIGNATURE,
                escape_id: esc_id::RM_CONTROL_INLINE,
                reserved0: [0; 3],
                context_id: 0,
                reserved1: [0; 3],
            }
            .encode(&mut inline_buf[..NVL_ESC_HEADER_BYTES])
            .unwrap();
            RmControlInlineHeader {
                h_client: client,
                h_object: i2c_obj,
                cmd: i2c::CMD_I2C_TRANSACTION,
                params_size: i2c::NV402C_CTRL_I2C_TRANSACTION_PARAMS_BYTES as u32,
                status: 0x1234_5678,
            }
            .encode(
                &mut inline_buf
                    [NVL_ESC_HEADER_BYTES..NVL_ESC_HEADER_BYTES + RmControlInlineHeader::SIZE],
            )
            .unwrap();
            inline_buf[NVL_ESC_HEADER_BYTES + RmControlInlineHeader::SIZE..]
                .copy_from_slice(&*tx_params);
            assert_eq!(
                unsafe { super::dxgk_try_i2c_transaction(ctx_ptr, &mut inline_buf) },
                Some(nv_win_abi::NtStatus::SUCCESS.raw())
            );
            assert_eq!(
                RmControlInlineHeader::decode(
                    &inline_buf
                        [NVL_ESC_HEADER_BYTES..NVL_ESC_HEADER_BYTES + RmControlInlineHeader::SIZE]
                )
                .unwrap()
                .status,
                NvStatus::OK.0
            );
            assert_eq!(*read_dst, expected_24);

            // Out-of-line 0x0500_0024 through dxgk_try_i2c_transaction.
            read_dst.fill(0);
            let mut ool_buf = [0u8; NVL_ESC_HEADER_BYTES + RmControl::SIZE];
            NvlEscapeHeader {
                signature: NVL_ESC_SIGNATURE,
                version: NVL_ESC_VERSION_1_2,
                size: ool_buf.len() as u32,
                client_signature: NVL_ESC_CLIENT_SIGNATURE,
                escape_id: esc_id::RM_CONTROL,
                reserved0: [0; 3],
                context_id: 0,
                reserved1: [0; 3],
            }
            .encode(&mut ool_buf[..NVL_ESC_HEADER_BYTES])
            .unwrap();
            RmControl {
                h_client: client,
                h_object: i2c_obj,
                cmd: i2c::CMD_I2C_TRANSACTION,
                flags: 0,
                params: tx_params.as_mut_ptr() as u64,
                params_size: i2c::NV402C_CTRL_I2C_TRANSACTION_PARAMS_BYTES as u32,
                status: 0x1234_5678,
            }
            .encode(&mut ool_buf[NVL_ESC_HEADER_BYTES..])
            .unwrap();
            assert_eq!(
                unsafe { super::dxgk_try_i2c_transaction(ctx_ptr, &mut ool_buf) },
                Some(nv_win_abi::NtStatus::SUCCESS.raw())
            );
            assert_eq!(
                RmControl::decode(&ool_buf[NVL_ESC_HEADER_BYTES..])
                    .unwrap()
                    .status,
                NvStatus::OK.0
            );
            assert_eq!(*read_dst, expected_24);

            // Wrong parameter size returns NV_ERR_INVALID_PARAM_STRUCT (0x3a) without sending RPC.
            let mut short_inline = [0u8; NVL_ESC_HEADER_BYTES + RmControlInlineHeader::SIZE + 8];
            NvlEscapeHeader {
                signature: NVL_ESC_SIGNATURE,
                version: NVL_ESC_VERSION_1_2,
                size: short_inline.len() as u32,
                client_signature: NVL_ESC_CLIENT_SIGNATURE,
                escape_id: esc_id::RM_CONTROL_INLINE,
                reserved0: [0; 3],
                context_id: 0,
                reserved1: [0; 3],
            }
            .encode(&mut short_inline[..NVL_ESC_HEADER_BYTES])
            .unwrap();
            RmControlInlineHeader {
                h_client: client,
                h_object: i2c_obj,
                cmd: i2c::CMD_I2C_TRANSACTION,
                params_size: 8,
                status: 0,
            }
            .encode(
                &mut short_inline
                    [NVL_ESC_HEADER_BYTES..NVL_ESC_HEADER_BYTES + RmControlInlineHeader::SIZE],
            )
            .unwrap();
            assert_eq!(
                unsafe { super::dxgk_try_i2c_transaction(ctx_ptr, &mut short_inline) },
                Some(nv_win_abi::NtStatus::SUCCESS.raw())
            );
            assert_eq!(
                RmControlInlineHeader::decode(
                    &short_inline
                        [NVL_ESC_HEADER_BYTES..NVL_ESC_HEADER_BYTES + RmControlInlineHeader::SIZE]
                )
                .unwrap()
                .status,
                0x3a
            );
            assert_eq!(unsafe { (*ctx.gsp_session).rpc_seq }, 6);
        }

        // 6. Write path (`bWrite = 1`): exercises `copy_in` outside spinlocks, verifies outgoing
        //    FINN payload in `cmdq` carries exact caller bytes, and confirms neither `NV_OK` nor
        //    `0x14` error copies bytes back to user space (`copy_out` never invoked).
        {
            use nv_win_core::gpu::gsp_rpc::unpack_message_620;
            let write_bytes: [u8; 4] = [0xde, 0xad, 0xbe, 0xef];
            let finn_len = i2c::finn_i2c_buffer_rw_size(write_bytes.len());
            let mut finn_write_ok = std::vec![0u8; finn_len];
            let expected_req = i2c::I2cBufferRwRequest {
                port_id: 5,
                flags: 0x10,
                device_address: 0x56,
                write: true,
                war_flags: 1,
                register_address: 0x42,
                message_length: write_bytes.len() as u32,
                message_ptr: 0x0000_0000_0020_0000,
            };
            assert_eq!(
                i2c::encode_i2c_buffer_rw_finn(
                    &expected_req,
                    Some(&write_bytes),
                    &mut finn_write_ok
                ),
                Some(finn_len)
            );
            push_msg(
                unsafe { &mut *ctx.gsp_session },
                6,
                func::GSP_RM_CONTROL,
                6,
                &make_ctrl(
                    i2c::CMD_I2C_TRANSACTION,
                    0,
                    i2c::RM_CONTROL_FLAG_SERIALIZED,
                    &finn_write_ok,
                ),
            );
            push_msg(
                unsafe { &mut *ctx.gsp_session },
                7,
                func::GSP_RM_CONTROL,
                7,
                &make_ctrl(
                    i2c::CMD_I2C_TRANSACTION,
                    0x14,
                    i2c::RM_CONTROL_FLAG_SERIALIZED,
                    &[],
                ),
            );
            ctx.bar0_map.write32(NV_PGSP_QUEUE_TAIL_0, 8);

            let mut w_params = [0u8; i2c::NV402C_CTRL_I2C_TRANSACTION_PARAMS_BYTES];
            w_params[0x00] = 5;
            w_params[0x04..0x08].copy_from_slice(&0x10u32.to_le_bytes());
            w_params[0x08..0x0a].copy_from_slice(&0x0056u16.to_le_bytes());
            w_params[0x0c..0x10].copy_from_slice(&i2c::I2C_TRANS_TYPE_BUFFER_RW.to_le_bytes());
            w_params[0x10] = 1; // bWrite = true
            w_params[0x14..0x18].copy_from_slice(&1u32.to_le_bytes());
            w_params[0x18] = 0x42;
            w_params[0x1c..0x20].copy_from_slice(&(write_bytes.len() as u32).to_le_bytes());
            w_params[0x20..0x28].copy_from_slice(&0x0000_0000_0020_0000u64.to_le_bytes());

            // 6a. Successful write copies from user, sends exact FINN payload, never calls copy_out.
            let mut copy_in_seen = false;
            let mut copy_out_called = false;
            let st_ok = unsafe {
                crate::admin::admin_i2c_transaction_buffer_rw(
                    ctx_ptr,
                    client,
                    i2c_obj,
                    Some(&w_params),
                    |va, dst| {
                        assert_eq!(va, 0x0000_0000_0020_0000);
                        dst.copy_from_slice(&write_bytes);
                        copy_in_seen = true;
                        true
                    },
                    |_, _| {
                        copy_out_called = true;
                        true
                    },
                )
            };
            assert_eq!(st_ok, NvStatus::OK);
            assert!(copy_in_seen);
            assert!(
                !copy_out_called,
                "I2C write success must not copy back to user"
            );
            assert_eq!(unsafe { (*ctx.gsp_session).rpc_seq }, 7);

            // Inspect cmdq slot 6 to verify exact serialized FINN bytes transmitted to GSP-RM.
            let gsp_ref = unsafe { &*ctx.gsp_session };
            let mem = unsafe { gsp_ref.shm_dma.as_ref().unwrap().as_bytes() };
            let off6 = gsp_ref.queues.cmdq_entry(6) as usize;
            let (_, rpc6, body6) =
                unpack_message_620(&mem[off6..off6 + MSG_PAGE_BYTES], false).unwrap();
            assert_eq!(rpc6.function, func::GSP_RM_CONTROL);
            assert_eq!(
                u32::from_le_bytes(body6[20..24].try_into().unwrap()),
                i2c::RM_CONTROL_FLAG_SERIALIZED
            );
            assert_eq!(
                &body6[RM_CONTROL_HEADER_BYTES..RM_CONTROL_HEADER_BYTES + finn_len],
                &finn_write_ok
            );
            let mut roundtrip = [0u8; 4];
            assert_eq!(
                i2c::decode_i2c_buffer_read_finn(
                    &body6[RM_CONTROL_HEADER_BYTES..RM_CONTROL_HEADER_BYTES + finn_len],
                    &mut roundtrip
                ),
                Some(4)
            );
            assert_eq!(roundtrip, write_bytes);

            // 6b. Failed write (0x14) also never calls copy_out.
            let mut err_copy_out_called = false;
            let st_err = unsafe {
                crate::admin::admin_i2c_transaction_buffer_rw(
                    ctx_ptr,
                    client,
                    i2c_obj,
                    Some(&w_params),
                    |_, dst| {
                        dst.copy_from_slice(&write_bytes);
                        true
                    },
                    |_, _| {
                        err_copy_out_called = true;
                        true
                    },
                )
            };
            assert_eq!(st_err, NvStatus(0x14));
            assert!(
                !err_copy_out_called,
                "I2C write failure must not copy back to user"
            );
            assert_eq!(unsafe { (*ctx.gsp_session).rpc_seq }, 8);

            // 6c. User copy_in failure returns INVALID_ARGUMENT without sending any GSP RPC.
            let st_bad_in = unsafe {
                crate::admin::admin_i2c_transaction_buffer_rw(
                    ctx_ptr,
                    client,
                    i2c_obj,
                    Some(&w_params),
                    |_, _| false,
                    |_, _| true,
                )
            };
            assert_eq!(st_bad_in, NvStatus::INVALID_ARGUMENT);
            assert_eq!(unsafe { (*ctx.gsp_session).rpc_seq }, 8);
        }

        unsafe {
            GspRuntimeSession::destroy(ctx.gsp_session);
            ctx.gsp_session = core::ptr::null_mut();
            ctx.bar0_map.unmap();
        }
    });
}

#[test]
fn admin_caps_v1_translates_live_gsp_and_dxgk_escapes() {
    use crate::dma::{DmaAllocation, DEFAULT_DMA_MAX_PHYS};
    use crate::gsp_session::GspRuntimeSession;
    use crate::pci::MappedBar0;
    use nv_win_abi::wddm::{
        esc_id, NvAdminIoctlHeader, NvlEscapeHeader, PciResourceBar, RmAlloc21,
        RmControlInlineHeader, NVL_ESC_CLIENT_SIGNATURE, NVL_ESC_HEADER_BYTES, NVL_ESC_SIGNATURE,
        NVL_ESC_STATUS_SUCCESS, NVL_ESC_VERSION_1_2,
    };
    use nv_win_abi::{NvStatus, RmControl, Wire};
    use nv_win_core::gpu::gsp_rpc::{
        func, pack_message_620, unpack_message_620, RmControlHeader, RpcHeader, MSG_PAGE_BYTES,
        NVDM_TYPE_RM_RPC, NV_PGSP_QUEUE_TAIL_0, RM_CONTROL_HEADER_BYTES,
    };
    use nv_win_core::rmapi::caps_v1::{cmd as caps_cmd, INVALID_PARAM_STRUCT};
    use nv_win_core::rmapi::{rm_class, RmServer};

    let alloc = |rm: &mut RmServer, h_root: u32, h_parent: u32, h_new: u32, class: u32| -> u32 {
        let mut buf = [0u8; NVL_ESC_HEADER_BYTES + RmAlloc21::SIZE];
        NvlEscapeHeader {
            signature: NVL_ESC_SIGNATURE,
            version: NVL_ESC_VERSION_1_2,
            size: buf.len() as u32,
            client_signature: NVL_ESC_CLIENT_SIGNATURE,
            escape_id: esc_id::RM_ALLOC_NVOS21,
            reserved0: [0; 3],
            context_id: 0,
            reserved1: [0; 3],
        }
        .encode(&mut buf[..NVL_ESC_HEADER_BYTES])
        .unwrap();
        RmAlloc21 {
            h_root,
            h_parent,
            h_new,
            class,
            params: 0,
            status: 0,
            _pad: 0,
        }
        .encode(&mut buf[NVL_ESC_HEADER_BYTES..])
        .unwrap();
        rm.dispatch_nvl_escape(None, &mut buf).unwrap();
        let out = RmAlloc21::decode(&buf[NVL_ESC_HEADER_BYTES..]).unwrap();
        assert_eq!(out.status, NvStatus::OK.0);
        out.h_new
    };

    let push_reply = |gsp: &mut GspRuntimeSession,
                      slot: u32,
                      seq: u32,
                      object: u32,
                      cmd: u32,
                      status: u32,
                      params: &[u8]| {
        let total = RM_CONTROL_HEADER_BYTES + params.len();
        let mut body = std::vec![0u8; total];
        RmControlHeader {
            client: 0xc1d0_0001,
            object,
            cmd,
            status,
            params_size: params.len() as u32,
            flags: 0,
            metadata: [0, 0],
        }
        .encode(params, &mut body)
        .unwrap();
        let mut rpc = RpcHeader::request(func::GSP_RM_CONTROL, total as u32, seq, 0);
        rpc.rpc_result = 0;
        let mut page = [0u8; MSG_PAGE_BYTES];
        pack_message_620(&mut page, NVDM_TYPE_RM_RPC, &rpc, &body, false, None).unwrap();
        let off = gsp.queues.msgq_entry(slot) as usize;
        let mem = unsafe { gsp.shm_dma.as_mut().unwrap().as_bytes_mut() };
        mem[off..off + MSG_PAGE_BYTES].copy_from_slice(&page);
    };

    with_adapter(|ctx| {
        ctx.bar0_map = unsafe {
            MappedBar0::map(PciResourceBar {
                bar_index: 0,
                flags: 0,
                physical_address: 0x1000,
                size: 0x112000,
            })
        }
        .unwrap();
        ctx.gsp_session = unsafe { GspRuntimeSession::alloc_uninit() };
        assert!(!ctx.gsp_session.is_null());
        let gsp = unsafe { &mut *ctx.gsp_session };
        gsp.shm_dma = unsafe {
            DmaAllocation::alloc_coherent(gsp.queues.total_bytes() as usize, DEFAULT_DMA_MAX_PHYS)
        };
        assert!(gsp.shm_dma.is_some());
        gsp.ready = true;
        gsp.static_info.internal_client = 0xc1d0_0001;
        gsp.static_info.internal_device = 0x0080_0001;
        gsp.internal_subdevice = 0x2080_0001;

        let client_a = alloc(&mut ctx.rm_server, 0, 0, 0, rm_class::NV01_ROOT_CLIENT);
        let dev_a = alloc(
            &mut ctx.rm_server,
            client_a,
            client_a,
            0x0080_000a,
            rm_class::NV01_DEVICE_0,
        );
        let sub_a = alloc(
            &mut ctx.rm_server,
            client_a,
            dev_a,
            0x2080_000a,
            rm_class::NV20_SUBDEVICE_0,
        );
        let client_b = alloc(&mut ctx.rm_server, 0, 0, 0, rm_class::NV01_ROOT_CLIENT);

        // Slot 0: 0x0080_1b02 (NVENC_GET_CAPS_V2, 12 B -> capsTbl[0..6])
        let mut nvenc_v2 = [0u8; 12];
        nvenc_v2[..6].copy_from_slice(&[0x11, 0x22, 0x33, 0x44, 0x55, 0x66]);
        push_reply(
            gsp,
            0,
            0,
            0x0080_0001,
            caps_cmd::NV0080_CTRL_CMD_NVENC_GET_CAPS_V2,
            0,
            &nvenc_v2,
        );
        // Slot 1: 0x0080_1c02 (NVDEC_GET_CAPS_V2, 12 B -> capsTbl[0..8], instanceId = 2)
        let mut nvdec_v2 = [0u8; 12];
        nvdec_v2[..8].copy_from_slice(&[0xa1, 0xa2, 0xa3, 0xa4, 0xa5, 0xa6, 0xa7, 0xa8]);
        nvdec_v2[8..12].copy_from_slice(&2u32.to_le_bytes());
        push_reply(
            gsp,
            1,
            1,
            0x0080_0001,
            caps_cmd::NV0080_CTRL_CMD_NVDEC_GET_CAPS_V2,
            0,
            &nvdec_v2,
        );
        // Slot 2: 0x2080_2a07 (CE_GET_PHYSICAL_CAPS via CE_GET_CAPS_V2, 8 B -> capsTbl[4..6])
        let mut ce_phys = [0u8; 8];
        ce_phys[0..4].copy_from_slice(&0x10u32.to_le_bytes());
        ce_phys[4..6].copy_from_slice(&[0x5a, 0xc3]);
        push_reply(gsp, 2, 2, 0x2080_0001, 0x2080_2a07, 0, &ce_phys);
        // Slot 3: NVENC_GET_CAPS_V2 again for handle_admin_rm_control_nvos54 end-to-end test.
        push_reply(
            gsp,
            3,
            3,
            0x0080_0001,
            caps_cmd::NV0080_CTRL_CMD_NVENC_GET_CAPS_V2,
            0,
            &nvenc_v2,
        );
        // Slot 4: NVENC_GET_CAPS_V2 for valid inline dxgk_ddi_escape (0x0500_002b).
        push_reply(
            gsp,
            4,
            4,
            0x0080_0001,
            caps_cmd::NV0080_CTRL_CMD_NVENC_GET_CAPS_V2,
            0,
            &nvenc_v2,
        );
        // Slot 5: CE_GET_PHYSICAL_CAPS for valid out-of-line dxgk_ddi_escape (0x0500_0024).
        push_reply(gsp, 5, 5, 0x2080_0001, 0x2080_2a07, 0, &ce_phys);
        ctx.bar0_map.write32(NV_PGSP_QUEUE_TAIL_0, 6);

        let ctx_ptr = core::ptr::from_mut(ctx);

        // 1. NVENC_GET_CAPS (0x0080_1b01) translates to 0x0080_1b02 and copies 6 bytes out.
        let mut p16 = [0u8; 16];
        p16[0..4].copy_from_slice(&6u32.to_le_bytes());
        p16[8..16].copy_from_slice(&0x30000u64.to_le_bytes());
        let mut out6 = [0u8; 6];
        assert_eq!(
            unsafe {
                crate::admin::admin_caps_v1(
                    ctx_ptr,
                    client_a,
                    dev_a,
                    caps_cmd::NV0080_CTRL_CMD_NVENC_GET_CAPS,
                    &p16,
                    |va, src| {
                        assert_eq!(va, 0x30000);
                        out6.copy_from_slice(src);
                        true
                    },
                )
            },
            Some(NvStatus::OK)
        );
        assert_eq!(out6, [0x11, 0x22, 0x33, 0x44, 0x55, 0x66]);

        // 2. NVDEC_GET_CAPS (0x0080_1c01, 24 B) forwards instanceId = 2 and copies 8 bytes out.
        let mut p24 = [0u8; 24];
        p24[0..4].copy_from_slice(&8u32.to_le_bytes());
        p24[8..16].copy_from_slice(&0x40000u64.to_le_bytes());
        p24[16..20].copy_from_slice(&2u32.to_le_bytes());
        let mut out8 = [0u8; 8];
        assert_eq!(
            unsafe {
                crate::admin::admin_caps_v1(
                    ctx_ptr,
                    client_a,
                    dev_a,
                    caps_cmd::NV0080_CTRL_CMD_NVDEC_GET_CAPS,
                    &p24,
                    |va, src| {
                        assert_eq!(va, 0x40000);
                        out8.copy_from_slice(src);
                        true
                    },
                )
            },
            Some(NvStatus::OK)
        );
        assert_eq!(out8, [0xa1, 0xa2, 0xa3, 0xa4, 0xa5, 0xa6, 0xa7, 0xa8]);
        // Verify transmitted GSP-RM cmdq slot 1 carried instanceId = 2 at V2 offset +8.
        {
            let gsp_ref = unsafe { &*ctx.gsp_session };
            let mem = unsafe { gsp_ref.shm_dma.as_ref().unwrap().as_bytes() };
            let off1 = gsp_ref.queues.cmdq_entry(1) as usize;
            let (_, _, body1) =
                unpack_message_620(&mem[off1..off1 + MSG_PAGE_BYTES], false).unwrap();
            let (hdr1, req1) = RmControlHeader::decode(body1).unwrap();
            assert_eq!(hdr1.cmd, caps_cmd::NV0080_CTRL_CMD_NVDEC_GET_CAPS_V2);
            assert_eq!(u32::from_le_bytes(req1[8..12].try_into().unwrap()), 2);
        }

        // 3. CE_GET_CAPS (0x2080_2a01, 16 B) translates -> 0x2080_2a03 -> 0x2080_2a07.
        let mut ce16 = [0u8; 16];
        ce16[0..4].copy_from_slice(&0x10u32.to_le_bytes());
        ce16[4..8].copy_from_slice(&2u32.to_le_bytes());
        ce16[8..16].copy_from_slice(&0x50000u64.to_le_bytes());
        let mut out2 = [0u8; 2];
        assert_eq!(
            unsafe {
                crate::admin::admin_caps_v1(
                    ctx_ptr,
                    client_a,
                    sub_a,
                    caps_cmd::NV2080_CTRL_CMD_CE_GET_CAPS,
                    &ce16,
                    |va, src| {
                        assert_eq!(va, 0x50000);
                        out2.copy_from_slice(src);
                        true
                    },
                )
            },
            Some(NvStatus::OK)
        );
        assert_eq!(out2, [0x5a, 0xc3]);

        // 4. Validation & ownership errors: wrong size, null ptr, cross-client handle.
        assert_eq!(
            unsafe {
                crate::admin::admin_caps_v1(
                    ctx_ptr,
                    client_a,
                    dev_a,
                    caps_cmd::NV0080_CTRL_CMD_NVENC_GET_CAPS,
                    &[0u8; 8],
                    |_, _| true,
                )
            },
            Some(INVALID_PARAM_STRUCT)
        );
        assert_eq!(
            unsafe {
                crate::admin::admin_caps_v1(
                    ctx_ptr,
                    client_b,
                    dev_a,
                    caps_cmd::NV0080_CTRL_CMD_NVENC_GET_CAPS,
                    &p16,
                    |_, _| true,
                )
            },
            Some(NvStatus::OBJECT_NOT_FOUND)
        );
        // Inline escape with wrong psize returns INVALID_PARAM_STRUCT without hitting GSP.
        let mut bad_inline = [0u8; NVL_ESC_HEADER_BYTES + RmControlInlineHeader::SIZE + 8];
        NvlEscapeHeader {
            signature: NVL_ESC_SIGNATURE,
            version: NVL_ESC_VERSION_1_2,
            size: bad_inline.len() as u32,
            client_signature: NVL_ESC_CLIENT_SIGNATURE,
            escape_id: esc_id::RM_CONTROL_INLINE,
            reserved0: [0; 3],
            context_id: 0,
            reserved1: [0; 3],
        }
        .encode(&mut bad_inline[..NVL_ESC_HEADER_BYTES])
        .unwrap();
        RmControlInlineHeader {
            h_client: client_a,
            h_object: dev_a,
            cmd: caps_cmd::NV0080_CTRL_CMD_NVENC_GET_CAPS,
            params_size: 8,
            status: 0,
        }
        .encode(
            &mut bad_inline
                [NVL_ESC_HEADER_BYTES..NVL_ESC_HEADER_BYTES + RmControlInlineHeader::SIZE],
        )
        .unwrap();
        assert_eq!(
            unsafe { super::dxgk_try_caps_v1(ctx_ptr, &mut bad_inline) },
            Some(nv_win_abi::NtStatus::SUCCESS.raw())
        );
        let bad_out = RmControlInlineHeader::decode(
            &bad_inline[NVL_ESC_HEADER_BYTES..NVL_ESC_HEADER_BYTES + RmControlInlineHeader::SIZE],
        )
        .unwrap();
        assert_eq!(bad_out.status, INVALID_PARAM_STRUCT.0);

        // 5. End-to-end NvAdminDevice NVOS54 (0x0500_0024) path copies capsTbl into user memory.
        const ESC_LEN: usize = NVL_ESC_HEADER_BYTES + RmControl::SIZE;
        const PAYLOAD_OFF: usize = NvAdminIoctlHeader::SIZE + NVL_ESC_HEADER_BYTES;
        const TOTAL: usize = NvAdminIoctlHeader::SIZE + ESC_LEN;
        let mut caps_dst = std::boxed::Box::new([0u8; 6]);
        assert!((caps_dst.as_ptr() as u64) < 0x0000_7fff_ffff_0000);
        let mut v1_box = std::boxed::Box::new([0u8; 16]);
        v1_box[0..4].copy_from_slice(&6u32.to_le_bytes());
        v1_box[8..16].copy_from_slice(&(caps_dst.as_mut_ptr() as u64).to_le_bytes());
        let mut admin_buf = [0u8; TOTAL];
        NvAdminIoctlHeader {
            adapter_id: 0,
            flags: 0,
            escape_size: ESC_LEN as u32,
        }
        .encode(&mut admin_buf[..NvAdminIoctlHeader::SIZE])
        .unwrap();
        NvlEscapeHeader {
            signature: NVL_ESC_SIGNATURE,
            version: NVL_ESC_VERSION_1_2,
            size: ESC_LEN as u32,
            client_signature: NVL_ESC_CLIENT_SIGNATURE,
            escape_id: esc_id::RM_CONTROL,
            reserved0: [0; 3],
            context_id: 0,
            reserved1: [0; 3],
        }
        .encode(&mut admin_buf[NvAdminIoctlHeader::SIZE..PAYLOAD_OFF])
        .unwrap();
        RmControl {
            h_client: client_a,
            h_object: dev_a,
            cmd: caps_cmd::NV0080_CTRL_CMD_NVENC_GET_CAPS,
            flags: 0,
            params: v1_box.as_mut_ptr() as u64,
            params_size: 16,
            status: 0x1234_5678,
        }
        .encode(&mut admin_buf[PAYLOAD_OFF..PAYLOAD_OFF + RmControl::SIZE])
        .unwrap();
        assert_eq!(
            unsafe { crate::admin::handle_admin_rm_control_nvos54(ctx_ptr, &mut admin_buf) },
            Ok(TOTAL)
        );
        assert_eq!(
            u32::from_le_bytes(
                admin_buf[NvAdminIoctlHeader::SIZE + 0x2c..NvAdminIoctlHeader::SIZE + 0x30]
                    .try_into()
                    .unwrap()
            ),
            NVL_ESC_STATUS_SUCCESS
        );
        let admin_out =
            RmControl::decode(&admin_buf[PAYLOAD_OFF..PAYLOAD_OFF + RmControl::SIZE]).unwrap();
        assert_eq!(admin_out.status, NvStatus::OK.0);
        assert_eq!(*caps_dst, [0x11, 0x22, 0x33, 0x44, 0x55, 0x66]);
        assert_eq!(unsafe { (*ctx.gsp_session).rpc_seq }, 4);

        // 6. Valid inline WDDM escape (0x0500_002b) through dxgk_ddi_escape copies 6 bytes.
        let mut inline_dst = std::boxed::Box::new([0u8; 6]);
        assert!((inline_dst.as_ptr() as u64) < 0x0000_7fff_ffff_0000);
        let mut inline_pkt = [0u8; NVL_ESC_HEADER_BYTES + RmControlInlineHeader::SIZE + 16];
        NvlEscapeHeader {
            signature: NVL_ESC_SIGNATURE,
            version: NVL_ESC_VERSION_1_2,
            size: inline_pkt.len() as u32,
            client_signature: NVL_ESC_CLIENT_SIGNATURE,
            escape_id: esc_id::RM_CONTROL_INLINE,
            reserved0: [0; 3],
            context_id: 0,
            reserved1: [0; 3],
        }
        .encode(&mut inline_pkt[..NVL_ESC_HEADER_BYTES])
        .unwrap();
        RmControlInlineHeader {
            h_client: client_a,
            h_object: dev_a,
            cmd: caps_cmd::NV0080_CTRL_CMD_NVENC_GET_CAPS,
            params_size: 16,
            status: 0xdead_beef,
        }
        .encode(
            &mut inline_pkt
                [NVL_ESC_HEADER_BYTES..NVL_ESC_HEADER_BYTES + RmControlInlineHeader::SIZE],
        )
        .unwrap();
        inline_pkt[0x44..0x48].copy_from_slice(&6u32.to_le_bytes());
        inline_pkt[0x4c..0x54].copy_from_slice(&(inline_dst.as_mut_ptr() as u64).to_le_bytes());
        let mut esc_inline: DxgkArgEscape = unsafe { core::mem::zeroed() };
        esc_inline.private_driver_data = inline_pkt.as_mut_ptr().cast();
        esc_inline.private_driver_data_size = inline_pkt.len() as u32;
        assert_eq!(
            unsafe { dxgk_ddi_escape(ctx_ptr.cast(), &esc_inline) },
            nv_win_abi::NtStatus::SUCCESS.raw()
        );
        let inline_out = RmControlInlineHeader::decode(
            &inline_pkt[NVL_ESC_HEADER_BYTES..NVL_ESC_HEADER_BYTES + RmControlInlineHeader::SIZE],
        )
        .unwrap();
        assert_eq!(inline_out.status, NvStatus::OK.0);
        assert_eq!(*inline_dst, [0x11, 0x22, 0x33, 0x44, 0x55, 0x66]);
        assert_eq!(unsafe { (*ctx.gsp_session).rpc_seq }, 5);

        // 7. Valid out-of-line WDDM escape (0x0500_0024) through dxgk_ddi_escape copies CE caps.
        let mut ool_dst = std::boxed::Box::new([0u8; 2]);
        assert!((ool_dst.as_ptr() as u64) < 0x0000_7fff_ffff_0000);
        let mut ool_params = std::boxed::Box::new([0u8; 16]);
        ool_params[0..4].copy_from_slice(&0x10u32.to_le_bytes());
        ool_params[4..8].copy_from_slice(&2u32.to_le_bytes());
        ool_params[8..16].copy_from_slice(&(ool_dst.as_mut_ptr() as u64).to_le_bytes());
        let mut ool_pkt = [0u8; NVL_ESC_HEADER_BYTES + RmControl::SIZE];
        NvlEscapeHeader {
            signature: NVL_ESC_SIGNATURE,
            version: NVL_ESC_VERSION_1_2,
            size: ool_pkt.len() as u32,
            client_signature: NVL_ESC_CLIENT_SIGNATURE,
            escape_id: esc_id::RM_CONTROL,
            reserved0: [0; 3],
            context_id: 0,
            reserved1: [0; 3],
        }
        .encode(&mut ool_pkt[..NVL_ESC_HEADER_BYTES])
        .unwrap();
        RmControl {
            h_client: client_a,
            h_object: sub_a,
            cmd: caps_cmd::NV2080_CTRL_CMD_CE_GET_CAPS,
            flags: 0,
            params: ool_params.as_mut_ptr() as u64,
            params_size: 16,
            status: 0xdead_beef,
        }
        .encode(&mut ool_pkt[NVL_ESC_HEADER_BYTES..])
        .unwrap();
        let mut esc_ool: DxgkArgEscape = unsafe { core::mem::zeroed() };
        esc_ool.private_driver_data = ool_pkt.as_mut_ptr().cast();
        esc_ool.private_driver_data_size = ool_pkt.len() as u32;
        assert_eq!(
            unsafe { dxgk_ddi_escape(ctx_ptr.cast(), &esc_ool) },
            nv_win_abi::NtStatus::SUCCESS.raw()
        );
        let ool_out = RmControl::decode(&ool_pkt[NVL_ESC_HEADER_BYTES..]).unwrap();
        assert_eq!(ool_out.status, NvStatus::OK.0);
        assert_eq!(*ool_dst, [0x5a, 0xc3]);
        assert_eq!(unsafe { (*ctx.gsp_session).rpc_seq }, 6);

        // 8. A timeout that makes GSP-RM fatal (3rd unanswered request) must return TIMEOUT
        //    rather than falling through to local RM (which would return OK with zero CE caps),
        //    and subsequent calls return RESET_REQUIRED.
        unsafe {
            (*ctx.gsp_session).health.timed_out();
            (*ctx.gsp_session).health.timed_out();
        }
        let mut copied_after_timeout = false;
        assert_eq!(
            unsafe {
                crate::admin::admin_caps_v1(
                    ctx_ptr,
                    client_a,
                    sub_a,
                    caps_cmd::NV2080_CTRL_CMD_CE_GET_CAPS,
                    &ce16,
                    |_, _| {
                        copied_after_timeout = true;
                        true
                    },
                )
            },
            Some(NvStatus::TIMEOUT)
        );
        assert!(!copied_after_timeout);
        assert!(unsafe { (*ctx.gsp_session).health.fatal() });
        assert_eq!(
            unsafe {
                crate::admin::admin_caps_v1(
                    ctx_ptr,
                    client_a,
                    dev_a,
                    caps_cmd::NV0080_CTRL_CMD_NVENC_GET_CAPS,
                    &p16,
                    |_, _| true,
                )
            },
            Some(NvStatus::RESET_REQUIRED)
        );

        unsafe {
            GspRuntimeSession::destroy(ctx.gsp_session);
            ctx.gsp_session = core::ptr::null_mut();
            ctx.bar0_map.unmap();
        }
    });
}
