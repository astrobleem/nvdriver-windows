//! Cold GM200 PMU reset and memory-scrub completion only.
//! No board application, firmware transfer, execution, runtime PMU protocol,
//! interrupt enable, graphics engine activation, or readiness publication.
//!
//! Adapted from MIT-licensed Linux v6.12 Nouveau source:
//! nvkm/falcon/gm200.c and base.c, nvkm/subdev/pmu/gm200.c and base.c,
//! nvkm/subdev/mc/{base,nv04,gk104,gk20a}.c, nvkm/subdev/devinit/gm200.c.
//! Copyright 2012, 2013, 2014, 2016, 2022 Red Hat Inc.
//! Copyright (c) 2016 NVIDIA CORPORATION. All rights reserved.
//! SPDX-License-Identifier: MIT
//!
//! Permission is hereby granted, free of charge, to any person obtaining a copy
//! of this software and associated documentation files (the "Software"), to deal
//! in the Software without restriction, including without limitation the rights
//! to use, copy, modify, merge, publish, distribute, sublicense, and/or sell
//! copies of the Software, and to permit persons to whom the Software is
//! furnished to do so, subject to the following conditions:
//!
//! The above copyright notice and this permission notice shall be included in all
//! copies or substantial portions of the Software.
//!
//! THE SOFTWARE IS PROVIDED "AS IS", WITHOUT WARRANTY OF ANY KIND, EXPRESS OR
//! IMPLIED, INCLUDING BUT NOT LIMITED TO THE WARRANTIES OF MERCHANTABILITY,
//! FITNESS FOR A PARTICULAR PURPOSE AND NONINFRINGEMENT. IN NO EVENT SHALL THE
//! AUTHORS OR COPYRIGHT HOLDERS BE LIABLE FOR ANY CLAIM, DAMAGES OR OTHER
//! LIABILITY, WHETHER IN AN ACTION OF CONTRACT, TORT OR OTHERWISE, ARISING FROM,
//! OUT OF OR IN CONNECTION WITH THE SOFTWARE OR THE USE OR OTHER DEALINGS IN THE
//! SOFTWARE.
#![forbid(unsafe_code)]

use crate::gpu::chip_arch::ArchFamily;
use crate::gpu::pre_gsp::falcon::{FALCON_DMACTL, FALCON_MAILBOX0, PMU_BASE};
use crate::gpu::pre_gsp::mc::NV_PMC_ENABLE;
use crate::gpu::MmioAccess;
use nv_win_abi::NvStatus;

// Only the normal PMU cold-reset mapping selected by Nouveau's GM200
// pre-TOP Devinit path is supported here; never reset unrelated engines.
const PMU_ENABLE_MASK: u32 = 0x0000_2000;
const PMU_INTERRUPT_CONFIG: u32 = 0x0048;
const PMU_PENDING_INTERRUPT_CLEAR: u32 = 0x0014;
const PMU_DEVICE_ID: u32 = 0x0084;
const PMU_SCRUB_BUSY_MASK: u32 = 0x0000_0006;
const SCRUB_WINDOW_100NS: u64 = 100_000; // Nouveau's 10 ms bound
const MAX_SCRUB_SAMPLES: u32 = 256;

pub trait Gm200ColdPmuHost: MmioAccess {
    /// A real monotonic high-resolution clock; units of 100 ns.
    fn monotonic_100ns(&mut self) -> Result<u64, NvStatus>;
    /// Brief bounded wait, at a legal host execution level.
    fn wait_short(&mut self) -> Result<(), NvStatus>;
    /// PASSIVE_LEVEL bounded delay for the actual Devinit mailbox wait.
    fn wait_completion_poll(&mut self) -> Result<(), NvStatus>;
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PmuResetCleanup {
    NotAttempted,
    DisabledConfirmed,
    OwnershipMustBeRetained,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Gm200PmuResetError {
    pub status: NvStatus,
    pub cleanup: PmuResetCleanup,
}

/// Receipt for memory scrub only, not a POST or firmware/runtime receipt.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Gm200PmuScrubReceipt {
    pub elapsed_100ns: u64,
}

fn checked_read(host: &impl MmioAccess, offset: u32) -> Result<u32, NvStatus> {
    let value = host.read32(offset);
    if value == u32::MAX {
        Err(NvStatus::INSUFFICIENT_RESOURCES)
    } else {
        Ok(value)
    }
}

fn set_pmu_enabled(host: &mut impl MmioAccess, enabled: bool) -> Result<(), NvStatus> {
    let before = checked_read(host, NV_PMC_ENABLE)?;
    let next = if enabled {
        before | PMU_ENABLE_MASK
    } else {
        before & !PMU_ENABLE_MASK
    };
    host.write32(NV_PMC_ENABLE, next);
    let after = checked_read(host, NV_PMC_ENABLE)?;
    if (after & PMU_ENABLE_MASK != 0) != enabled {
        return Err(NvStatus::STATE_IN_USE);
    }
    Ok(())
}

fn disable_pmu(host: &mut impl MmioAccess) -> Result<(), NvStatus> {
    if checked_read(host, NV_PMC_ENABLE)? & PMU_ENABLE_MASK == 0 {
        return Ok(());
    }
    // GM200's normal Falcon disable path: only local interrupt state and
    // its own MC enable bit are changed, not the core engine mask.
    let config = checked_read(host, PMU_BASE + PMU_INTERRUPT_CONFIG)?;
    host.write32(PMU_BASE + PMU_INTERRUPT_CONFIG, config & !3);
    host.write32(PMU_BASE + PMU_PENDING_INTERRUPT_CLEAR, u32::MAX);
    set_pmu_enabled(host, false)
}

fn enable_and_wait_for_scrub(
    host: &mut impl Gm200ColdPmuHost,
) -> Result<Gm200PmuScrubReceipt, NvStatus> {
    set_pmu_enabled(host, true)?;
    // Nouveau's reset-wait synchronization preserves the current mailbox
    // value; it does not synthesize a completed status.
    let mailbox = checked_read(host, PMU_BASE + FALCON_MAILBOX0)?;
    host.write32(PMU_BASE + FALCON_MAILBOX0, mailbox);
    let start = host.monotonic_100ns()?;
    let mut previous = start;
    for _ in 0..MAX_SCRUB_SAMPLES {
        let state = checked_read(host, PMU_BASE + FALCON_DMACTL)?;
        let now = host.monotonic_100ns()?;
        if now < previous {
            return Err(NvStatus::TIMEOUT);
        }
        previous = now;
        let elapsed = now.checked_sub(start).ok_or(NvStatus::TIMEOUT)?;
        if elapsed > SCRUB_WINDOW_100NS {
            return Err(NvStatus::TIMEOUT);
        }
        if state & PMU_SCRUB_BUSY_MASK == 0 {
            let id = checked_read(host, 0)?;
            host.write32(PMU_BASE + PMU_DEVICE_ID, id);
            return Ok(Gm200PmuScrubReceipt {
                elapsed_100ns: elapsed,
            });
        }
        if elapsed >= SCRUB_WINDOW_100NS {
            return Err(NvStatus::TIMEOUT);
        }
        host.wait_short()?;
    }
    Err(NvStatus::TIMEOUT)
}

/// Perform the cold GM200 PMU-only reset on an exclusively owned adapter.
/// The caller must already have authentic cold/pre-TOP ownership, must not
/// hold a spin lock or have active scheduler/firmware users, and must retain
/// ownership when cleanup cannot verify the PMU was disabled. This is an
/// unpublished transport primitive only; protected startup is not changed.
pub fn reset_owned_cold_gm200_pmu(
    host: &mut impl Gm200ColdPmuHost,
    family: ArchFamily,
    chip_id: u32,
) -> Result<Gm200PmuScrubReceipt, Gm200PmuResetError> {
    if family != ArchFamily::Maxwell2 || chip_id != 0x120 {
        return Err(Gm200PmuResetError {
            status: NvStatus::NOT_SUPPORTED,
            cleanup: PmuResetCleanup::NotAttempted,
        });
    }
    if let Err(status) = disable_pmu(host) {
        return Err(Gm200PmuResetError {
            status,
            cleanup: PmuResetCleanup::OwnershipMustBeRetained,
        });
    }
    match enable_and_wait_for_scrub(host) {
        Ok(receipt) => Ok(receipt),
        Err(status) => Err(Gm200PmuResetError {
            status,
            cleanup: if disable_pmu(host).is_ok() {
                PmuResetCleanup::DisabledConfirmed
            } else {
                PmuResetCleanup::OwnershipMustBeRetained
            },
        }),
    }
}

/// Exclusive prepared-PMU lifetime, constructed only by the successful
/// reset-and-scrub operation. It cannot be cloned or constructed externally.
#[must_use = "retain the prepared owner until normal completion or confirmed abort"]
pub struct Gm200PreparedPmu<'a, H: Gm200ColdPmuHost> {
    host: &'a mut H,
    scrub: Gm200PmuScrubReceipt,
    data_submitted: bool,
    closed: bool,
}

/// Source-side receipt only: this counts submitted opaque words, not
/// hardware verification, firmware launch, POST, or graphics readiness.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Gm200AppDataSubmission {
    pub submitted_bytes: u32,
}

pub fn prepare_owned_cold_gm200_pmu<'a, H: Gm200ColdPmuHost>(
    host: &'a mut H,
    family: ArchFamily,
    chip_id: u32,
) -> Result<Gm200PreparedPmu<'a, H>, Gm200PmuResetError> {
    let scrub = reset_owned_cold_gm200_pmu(host, family, chip_id)?;
    Ok(Gm200PreparedPmu {
        host,
        scrub,
        data_submitted: false,
        closed: false,
    })
}

impl<H: Gm200ColdPmuHost> Gm200PreparedPmu<'_, H> {
    pub fn scrub_receipt(&self) -> Gm200PmuScrubReceipt {
        self.scrub
    }

    /// Explicit normal abort. If disable cannot be confirmed, the caller
    /// must keep this owner and its resources rather than assume release.
    pub fn abort(&mut self) -> Result<PmuResetCleanup, Gm200PmuResetError> {
        match disable_pmu(self.host) {
            Ok(()) => {
                self.closed = true;
                Ok(PmuResetCleanup::DisabledConfirmed)
            }
            Err(status) => Err(Gm200PmuResetError {
                status,
                cleanup: PmuResetCleanup::OwnershipMustBeRetained,
            }),
        }
    }

    /// Caller supplies immutable authentic ROM bytes borrowed from the
    /// same accepted adapter's owned source, not an arbitrary code buffer.
    /// Structural metadata validation does not establish authenticity.
    /// The sole transfer target is the validated DEVINIT application DMEM
    /// span. No IMEM, signature handling, launch, or arbitrary writer.
    pub fn submit_owned_devinit_application_data(
        &mut self,
        rom: &[u8],
    ) -> Result<Gm200AppDataSubmission, NvStatus> {
        use crate::gpu::pre_gsp::gm200_devinit::inspect_gm200_devinit_application;
        if self.closed || self.data_submitted {
            return Err(NvStatus::STATE_IN_USE);
        }
        let app = inspect_gm200_devinit_application(rom)?;
        let length = usize::try_from(app.data_bytes).map_err(|_| NvStatus::INVALID_ARGUMENT)?;
        let end = app
            .data_rom_offset
            .checked_add(length)
            .ok_or(NvStatus::INVALID_ARGUMENT)?;
        let opaque = rom
            .get(app.data_rom_offset..end)
            .ok_or(NvStatus::INVALID_ARGUMENT)?;
        if app.data_pmu_offset & 3 != 0 || app.data_bytes & 3 != 0 {
            return Err(NvStatus::INVALID_ARGUMENT);
        }
        // The normal Falcon oneinit capability fields determine DMEM size
        // and port availability; do not assume a board-specific capacity.
        let cap = checked_read(self.host, PMU_BASE + 0x012c)?;
        let sizes = checked_read(self.host, PMU_BASE + super::falcon::FALCON_HWCFG)?;
        let ports = (cap >> 12) & 0xf;
        let limit = (sizes & 0x0003_fe00) >> 1;
        if ports == 0 || limit == 0 {
            return Err(NvStatus::NOT_SUPPORTED);
        }
        if app
            .data_pmu_offset
            .checked_add(app.data_bytes)
            .is_none_or(|end| end > limit)
        {
            return Err(NvStatus::INVALID_ARGUMENT);
        }

        // Exact normal GM200 PIO application-data transfer. Bytes stay
        // opaque: the little-endian words merely carry unchanged input.
        submit_dmem_words(self.host, app.data_pmu_offset, opaque);
        self.data_submitted = true;
        Ok(Gm200AppDataSubmission {
            submitted_bytes: app.data_bytes,
        })
    }
}

// Private word transfer only; both callers validate their descriptor-owned
// destination and complete immutable source span before reaching it.
fn submit_dmem_words(host: &mut impl MmioAccess, destination: u32, bytes: &[u8]) {
    host.write32(PMU_BASE + 0x01c0, (1 << 24) | destination);
    for word in bytes.chunks_exact(4) {
        host.write32(
            PMU_BASE + 0x01c4,
            u32::from_le_bytes([word[0], word[1], word[2], word[3]]),
        );
    }
}

/// A prepared PMU bound to exactly one immutable board ROM for the entire
/// normal application staging sequence. The caller must obtain its bytes
/// through the authentic accepted adapter owner; descriptor validation is
/// not cryptographic authentication.
#[must_use = "retain the owner until normal completion or confirmed abort"]
pub struct Gm200PreparedDevinit<'host, 'rom, H: Gm200ColdPmuHost> {
    prepared: Gm200PreparedPmu<'host, H>,
    rom: &'rom [u8],
    metadata: super::gm200_devinit::Gm200DevinitApplicationMetadata,
    projected: super::gm200_devinit::Gm200ProjectedBoardGeometry,
    required_imem_end: u32,
    instructions_submitted: bool,
    board_regions_submitted: bool,
    staging_failed: bool,
    launch_attempted: bool,
}

/// Submission count only. Secure-tagged bytes have not been authenticated
/// by the Falcon. No execution, signature operation or readiness claim.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Gm200ImemSubmission {
    pub boot_bytes: u32,
    pub secure_code_bytes: u32,
    pub zero_tail_bytes: u32,
}

pub fn prepare_owned_cold_gm200_devinit<'host, 'rom, H: Gm200ColdPmuHost>(
    host: &'host mut H,
    family: ArchFamily,
    chip_id: u32,
    rom: &'rom [u8],
) -> Result<Gm200PreparedDevinit<'host, 'rom, H>, Gm200PmuResetError> {
    // Validate descriptor/ranges before any reset, then keep this exact
    // immutable ROM borrow for both instruction and data submissions.
    let source =
        super::gm200_devinit::inspect_gm200_devinit_source_geometry(rom).map_err(|status| {
            Gm200PmuResetError {
                status,
                cleanup: PmuResetCleanup::NotAttempted,
            }
        })?;
    let metadata = source.application;
    // Confirm the descriptor-owned board argument layout before the reset.
    // The projection is only an expected source receipt, never a substitute
    // for the later hardware readback or the reported physical capacities.
    let projected =
        super::gm200_devinit::inspect_gm200_projected_board_geometry(rom).map_err(|status| {
            Gm200PmuResetError {
                status,
                cleanup: PmuResetCleanup::NotAttempted,
            }
        })?;
    let prepared = prepare_owned_cold_gm200_pmu(host, family, chip_id)?;
    Ok(Gm200PreparedDevinit {
        prepared,
        rom,
        metadata,
        projected,
        required_imem_end: source.required_imem_end,
        instructions_submitted: false,
        board_regions_submitted: false,
        staging_failed: false,
        launch_attempted: false,
    })
}

fn padded_imem_length(length: u32) -> Option<u32> {
    if length == 0 || length & 3 != 0 {
        return None;
    }
    length.checked_add(255).map(|n| n & !255)
}

/// Normal GM200 Devinit PIO source submission, following Nouveau's
/// pmu_code semantics for the two descriptor-defined sections. Exact
/// unchanged input words; only the documented final block is zero-padded.
/// No signature register changes, launch or alternate authentication.
fn submit_imem_section(
    host: &mut impl Gm200ColdPmuHost,
    destination: u32,
    words: &[u8],
    secure: bool,
) {
    host.write32(
        PMU_BASE + 0x0180,
        (1 << 24) | (if secure { 1 << 28 } else { 0 }) | destination,
    );
    for (block, bytes) in words.chunks(256).enumerate() {
        let addr = destination + (block as u32) * 256;
        host.write32(PMU_BASE + 0x0188, addr >> 8);
        for word in bytes.chunks_exact(4) {
            host.write32(
                PMU_BASE + 0x0184,
                u32::from_le_bytes([word[0], word[1], word[2], word[3]]),
            );
        }
        for _ in (bytes.len()..256).step_by(4) {
            host.write32(PMU_BASE + 0x0184, 0);
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Gm200BoardRegionSubmission {
    pub tables_declared_bytes: u32,
    pub tables_submitted_bytes: u32,
    pub scripts_declared_bytes: u32,
    pub scripts_submitted_bytes: u32,
}

fn contains_word(base: u32, end: u32, address: u32) -> bool {
    address & 3 == 0 && address >= base && address.checked_add(4).is_some_and(|n| n <= end)
}

// The published pmu_args operation selects a descriptor-owned DMEM word.
// This is only address selection for a metadata read, never a data write.
fn read_dmem_argument(host: &mut impl MmioAccess, address: u32) -> Result<u32, NvStatus> {
    host.write32(PMU_BASE + 0x01c0, address);
    checked_read(host, PMU_BASE + 0x01c4)
}

fn disjoint(a: (u32, u32), b: (u32, u32)) -> bool {
    a.1 <= b.0 || b.1 <= a.0
}

/// Submission receipts only; no signature, execution, POST, or readiness
/// claim. The prepared owner must remain alive after successful staging.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Gm200DevinitStagingReceipt {
    pub instructions: Gm200ImemSubmission,
    pub application: Gm200AppDataSubmission,
    pub board: Gm200BoardRegionSubmission,
}

impl<H: Gm200ColdPmuHost> Gm200PreparedDevinit<'_, '_, H> {
    /// After reset/scrub, validate the complete source geometry against the
    /// reported Falcon capacities and available ports before staging any
    /// instruction or data word. Individual stages still independently
    /// re-check their requirements and validate actual argument readback.
    fn validate_staging_capacity(&self) -> Result<(), NvStatus> {
        let cap = checked_read(self.prepared.host, PMU_BASE + 0x012c)?;
        let sizes = checked_read(self.prepared.host, PMU_BASE + super::falcon::FALCON_HWCFG)?;
        let imem_limit = (sizes & 0x1ff) << 8;
        let dmem_limit = (sizes & 0x0003_fe00) >> 1;
        if (cap >> 4) & 3 == 0
            || (cap >> 8) & 0xf == 0
            || (cap >> 12) & 0xf == 0
            || imem_limit == 0
            || dmem_limit == 0
        {
            return Err(NvStatus::NOT_SUPPORTED);
        }
        if self.required_imem_end > imem_limit || self.projected.required_dmem_end > dmem_limit {
            return Err(NvStatus::INVALID_ARGUMENT);
        }
        Ok(())
    }

    /// Single ordered staging transaction for the future authentic board
    /// owner. If any stage fails, retain the original status, latch the
    /// failed session against later writes/launch, and make one explicit
    /// PMU-disable attempt through the same owner. A failed disable must
    /// remain an ownership-retention error; it never implies release.
    pub fn stage_all(&mut self) -> Result<Gm200DevinitStagingReceipt, Gm200PmuResetError> {
        if self.prepared.closed
            || self.staging_failed
            || self.instructions_submitted
            || self.prepared.data_submitted
            || self.board_regions_submitted
            || self.launch_attempted
        {
            return Err(Gm200PmuResetError {
                status: NvStatus::STATE_IN_USE,
                cleanup: PmuResetCleanup::NotAttempted,
            });
        }
        let result = (|| {
            self.validate_staging_capacity()?;
            let instructions = self.submit_instruction_image()?;
            let application = self.submit_application_data()?;
            let board = self.submit_board_regions()?;
            Ok(Gm200DevinitStagingReceipt {
                instructions,
                application,
                board,
            })
        })();
        match result {
            Ok(receipt) => Ok(receipt),
            Err(status) => {
                self.staging_failed = true;
                let cleanup = match self.prepared.abort() {
                    Ok(proof) => proof,
                    Err(_) => PmuResetCleanup::OwnershipMustBeRetained,
                };
                Err(Gm200PmuResetError { status, cleanup })
            }
        }
    }

    /// Submit both opaque descriptor-defined instruction sections using the
    /// normal hardware tags. The secure code is never relabelled nonsecure.
    pub fn submit_instruction_image(&mut self) -> Result<Gm200ImemSubmission, NvStatus> {
        if self.prepared.closed || self.staging_failed || self.instructions_submitted {
            return Err(NvStatus::STATE_IN_USE);
        }
        let app = self.metadata;
        let invalid = NvStatus::INVALID_ARGUMENT;
        let boot_padded = padded_imem_length(app.boot_bytes).ok_or(invalid)?;
        let code_padded = padded_imem_length(app.code_bytes).ok_or(invalid)?;
        // Both sections use block-granular tags. Validate their complete
        // padded span and separation before making the first write.
        if app.boot_pmu_offset & 255 != 0
            || app.code_pmu_offset & 255 != 0
            || app.boot_pmu_offset.checked_add(boot_padded) != Some(app.code_pmu_offset)
        {
            return Err(invalid);
        }
        let end = app
            .code_pmu_offset
            .checked_add(code_padded)
            .ok_or(invalid)?;
        let boot_len = usize::try_from(app.boot_bytes).map_err(|_| invalid)?;
        let code_len = usize::try_from(app.code_bytes).map_err(|_| invalid)?;
        let boot = self
            .rom
            .get(app.boot_rom_offset..app.boot_rom_offset.checked_add(boot_len).ok_or(invalid)?)
            .ok_or(invalid)?;
        let code = self
            .rom
            .get(app.code_rom_offset..app.code_rom_offset.checked_add(code_len).ok_or(invalid)?)
            .ok_or(invalid)?;
        let cap = checked_read(self.prepared.host, PMU_BASE + 0x012c)?;
        let sizes = checked_read(self.prepared.host, PMU_BASE + super::falcon::FALCON_HWCFG)?;
        let secure_supported = (cap >> 4) & 3;
        let ports = (cap >> 8) & 0xf;
        let limit = (sizes & 0x1ff) << 8;
        if secure_supported == 0 || ports == 0 || limit == 0 {
            return Err(NvStatus::NOT_SUPPORTED);
        }
        if end > limit {
            return Err(invalid);
        }
        submit_imem_section(self.prepared.host, app.boot_pmu_offset, boot, false);
        submit_imem_section(self.prepared.host, app.code_pmu_offset, code, true);
        self.instructions_submitted = true;
        Ok(Gm200ImemSubmission {
            boot_bytes: app.boot_bytes,
            secure_code_bytes: app.code_bytes,
            zero_tail_bytes: (boot_padded - app.boot_bytes) + (code_padded - app.code_bytes),
        })
    }

    /// The combined source path follows the normal staging order and
    /// keeps the very same immutable ROM borrow used for the instructions.
    pub fn submit_application_data(&mut self) -> Result<Gm200AppDataSubmission, NvStatus> {
        if self.staging_failed || !self.instructions_submitted {
            return Err(NvStatus::STATE_IN_USE);
        }
        self.prepared
            .submit_owned_devinit_application_data(self.rom)
    }

    /// Submit the two board data regions after the descriptor-owned
    /// application has been staged. Destination metadata is obtained only
    /// via its own validated argument structure (Nouveau pmu_args).
    /// There is no arbitrary host-provided DMEM destination.
    pub fn submit_board_regions(&mut self) -> Result<Gm200BoardRegionSubmission, NvStatus> {
        if self.prepared.closed
            || self.staging_failed
            || !self.instructions_submitted
            || !self.prepared.data_submitted
            || self.board_regions_submitted
        {
            return Err(NvStatus::STATE_IN_USE);
        }
        let invalid = NvStatus::INVALID_ARGUMENT;
        let regions = super::gm200_devinit::gm200_board_region_metadata(self.rom)?;
        // Establish complete source spans and reported capacity first.
        let opaque = |region: super::gm200_devinit::Gm200BoardRegion| {
            let length = usize::try_from(region.submitted_bytes).map_err(|_| invalid)?;
            self.rom
                .get(region.rom_offset..region.rom_offset.checked_add(length).ok_or(invalid)?)
                .ok_or(invalid)
        };
        let tables = opaque(regions[0])?;
        let scripts = opaque(regions[1])?;
        let cap = checked_read(self.prepared.host, PMU_BASE + 0x012c)?;
        let sizes = checked_read(self.prepared.host, PMU_BASE + super::falcon::FALCON_HWCFG)?;
        let limit = (sizes & 0x0003_fe00) >> 1;
        if (cap >> 12) & 0xf == 0 || limit == 0 {
            return Err(NvStatus::NOT_SUPPORTED);
        }
        let app_base = self.metadata.data_pmu_offset;
        let app_end = app_base
            .checked_add(self.metadata.data_bytes)
            .ok_or(invalid)?;
        if app_end > limit || self.projected.required_dmem_end > limit {
            return Err(invalid);
        }

        let argument_pointer = self
            .metadata
            .args_pmu_offset
            .checked_add(8)
            .ok_or(invalid)?;
        if !contains_word(app_base, app_end, argument_pointer) {
            return Err(invalid);
        }
        // The two destination fields must both be in the originally
        // submitted application data span. We read metadata only, while
        // firmware is not executing, and validate all before data writes.
        let arguments = read_dmem_argument(self.prepared.host, argument_pointer)?;
        if arguments != self.projected.arguments_root {
            return Err(invalid);
        }
        let table_field = arguments.checked_add(8).ok_or(invalid)?;
        let scripts_field = arguments.checked_add(16).ok_or(invalid)?;
        if !contains_word(app_base, app_end, table_field)
            || !contains_word(app_base, app_end, scripts_field)
        {
            return Err(invalid);
        }
        let table_dst = read_dmem_argument(self.prepared.host, table_field)?;
        let scripts_dst = read_dmem_argument(self.prepared.host, scripts_field)?;
        // Accept no alternate destination, even if it would be in range.
        // The source words were staged unchanged and firmware has not run.
        // A mismatch must stop before either board-data transfer.
        if table_dst != self.projected.table_start || scripts_dst != self.projected.scripts_start {
            return Err(invalid);
        }
        let table_end = table_dst
            .checked_add(regions[0].submitted_bytes)
            .ok_or(invalid)?;
        let scripts_end = scripts_dst
            .checked_add(regions[1].submitted_bytes)
            .ok_or(invalid)?;
        let table_range = (table_dst, table_end);
        let scripts_range = (scripts_dst, scripts_end);
        let app_range = (app_base, app_end);
        if table_dst & 3 != 0
            || scripts_dst & 3 != 0
            || table_end > limit
            || scripts_end > limit
            || !disjoint(table_range, scripts_range)
            || !disjoint(table_range, app_range)
            || !disjoint(scripts_range, app_range)
        {
            return Err(invalid);
        }
        submit_dmem_words(self.prepared.host, table_dst, tables);
        submit_dmem_words(self.prepared.host, scripts_dst, scripts);
        self.board_regions_submitted = true;
        Ok(Gm200BoardRegionSubmission {
            tables_declared_bytes: regions[0].declared_bytes,
            tables_submitted_bytes: regions[0].submitted_bytes,
            scripts_declared_bytes: regions[1].declared_bytes,
            scripts_submitted_bytes: regions[1].submitted_bytes,
        })
    }

    pub fn abort(&mut self) -> Result<PmuResetCleanup, Gm200PmuResetError> {
        self.prepared.abort()
    }
}

/// Future sealed actual-launch owner. There is intentionally no production
/// constructor: it must come from a verified exclusive WDDM board owner and
/// that adapter's authentic ROM input, not a caller-provided ROM slice.
/// No current StartDevice path can construct this.
#[must_use = "retain actual board ownership until normal completion or verified abort"]
pub struct Gm200AuthenticDevinitLaunch<'session, 'host, 'rom, H: Gm200ColdPmuHost> {
    session: &'session mut Gm200PreparedDevinit<'host, 'rom, H>,
}

/// The application's observed mailbox completion only, not an independent
/// cryptographic attestation, persistent PMU response, or graphics readiness.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Gm200DevinitObservedCompletion {
    pub elapsed_100ns: u64,
}

const DEVINIT_REQUEST_MAILBOX: u32 = 0x0000_5000;
const DEVINIT_COMPLETION_BIT: u32 = 0x0000_2000;
const DEVINIT_WAIT_100NS: u64 = 20_000_000; // Nouveau's two seconds
const DEVINIT_MAX_SAMPLES: u32 = 2001;

impl<H: Gm200ColdPmuHost> Gm200AuthenticDevinitLaunch<'_, '_, '_, H> {
    /// The exact normal GM200 Devinit host launch/completion semantics from
    /// Linux v6.12 Nouveau devinit/gm200.c. No signature/key programming,
    /// alternate authentication, fake completion marker, or PMU response.
    pub fn launch_and_wait(
        &mut self,
    ) -> Result<Gm200DevinitObservedCompletion, Gm200PmuResetError> {
        let session = &mut *self.session;
        let refused = |status| Gm200PmuResetError {
            status,
            cleanup: PmuResetCleanup::NotAttempted,
        };
        if session.prepared.closed
            || session.staging_failed
            || !session.instructions_submitted
            || !session.prepared.data_submitted
            || !session.board_regions_submitted
            || session.launch_attempted
        {
            return Err(refused(NvStatus::STATE_IN_USE));
        }
        let app = session.metadata;
        let entry = app.init_pmu_offset;
        let boot_end = app
            .boot_pmu_offset
            .checked_add(app.boot_bytes)
            .ok_or_else(|| refused(NvStatus::INVALID_ARGUMENT))?;
        if entry & 3 != 0 || entry < app.boot_pmu_offset || entry >= boot_end {
            return Err(refused(NvStatus::INVALID_ARGUMENT));
        }
        // Sealed owner must not attempt another launch after an error.
        session.launch_attempted = true;
        let result = (|| {
            let host = &mut *session.prepared.host;
            // The documented request value has no completion bit set.
            // Clear stale reply state by the ordinary request, never by
            // forging the application's observed-completion condition.
            checked_read(host, PMU_BASE + FALCON_MAILBOX0)?;
            host.write32(PMU_BASE + FALCON_MAILBOX0, DEVINIT_REQUEST_MAILBOX);
            if checked_read(host, PMU_BASE + FALCON_MAILBOX0)? != DEVINIT_REQUEST_MAILBOX {
                return Err(NvStatus::STATE_IN_USE);
            }
            // Existing normal Falcon launch primitive, no secure/auth
            // configuration is bypassed or modified by this sequence.
            super::falcon::FalconUnit::PMU.start(host, entry, false, 1)?;
            let start = host.monotonic_100ns()?;
            let mut previous = start;
            for _ in 0..DEVINIT_MAX_SAMPLES {
                let mailbox = checked_read(host, PMU_BASE + FALCON_MAILBOX0)?;
                let now = host.monotonic_100ns()?;
                if now < previous {
                    return Err(NvStatus::TIMEOUT);
                }
                previous = now;
                let elapsed = now.checked_sub(start).ok_or(NvStatus::TIMEOUT)?;
                if elapsed > DEVINIT_WAIT_100NS {
                    return Err(NvStatus::TIMEOUT);
                }
                if mailbox & DEVINIT_COMPLETION_BIT != 0 {
                    return Ok(Gm200DevinitObservedCompletion {
                        elapsed_100ns: elapsed,
                    });
                }
                if elapsed >= DEVINIT_WAIT_100NS {
                    return Err(NvStatus::TIMEOUT);
                }
                host.wait_completion_poll()?;
            }
            Err(NvStatus::TIMEOUT)
        })();
        match result {
            Ok(observed) => Ok(observed),
            Err(status) => {
                let cleanup = match session.prepared.abort() {
                    Ok(proof) => proof,
                    Err(_) => PmuResetCleanup::OwnershipMustBeRetained,
                };
                Err(Gm200PmuResetError { status, cleanup })
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// In-memory source contract only. No real device or firmware is used.
    struct TestHost {
        mc: u32,
        config: u32,
        mailbox: u32,
        clock: u64,
        scrub_clear_at: Option<u64>,
        constant_clock: bool,
        fail_short_wait: bool,
        writes: u32,
        id_written: bool,
        fail_cleanup: bool,
        enabled_once: bool,
        data_limit: u32,
        data_ports: u32,
        data_words: [u32; 64],
        data_targets: [u32; 3],
        metadata_select: u32,
        metadata_reads: u32,
        synthetic_arg_root: u32,
        synthetic_table_dst: u32,
        synthetic_script_dst: u32,
        data_count: usize,
        data_control_writes: u32,
        code_limit: u32,
        code_ports: u32,
        secure_cap: u32,
        imem_control: [u32; 2],
        imem_tags: [u32; 2],
        imem_control_count: usize,
        imem_tag_count: usize,
        imem_words: usize,
        code_first_word: u32,
        code_tail_zero: bool,
        launch_requests: u32,
        launch_steps: u32,
        completion_waits: u32,
        observed_completion_on_wait: Option<u64>,
        completion_clock_error: bool,
        completion_clock_regress: bool,
        completion_wait_error: bool,
    }

    impl TestHost {
        fn new(clear_at: Option<u64>) -> Self {
            Self {
                mc: PMU_ENABLE_MASK | 0x4000_0100,
                config: 7,
                mailbox: 9,
                clock: 0,
                scrub_clear_at: clear_at,
                constant_clock: false,
                fail_short_wait: false,
                writes: 0,
                id_written: false,
                fail_cleanup: false,
                enabled_once: false,
                data_limit: 256,
                data_ports: 1,
                data_words: [0; 64],
                data_targets: [0; 3],
                metadata_select: u32::MAX,
                metadata_reads: 0,
                synthetic_arg_root: 80,
                synthetic_table_dst: 128,
                synthetic_script_dst: 144,
                data_count: 0,
                data_control_writes: 0,
                code_limit: 512,
                code_ports: 1,
                secure_cap: 1,
                imem_control: [0; 2],
                imem_tags: [0; 2],
                imem_control_count: 0,
                imem_tag_count: 0,
                imem_words: 0,
                code_first_word: 0,
                code_tail_zero: true,
                launch_requests: 0,
                launch_steps: 0,
                completion_waits: 0,
                observed_completion_on_wait: None,
                completion_clock_error: false,
                completion_clock_regress: false,
                completion_wait_error: false,
            }
        }
    }

    impl MmioAccess for TestHost {
        fn read32(&self, offset: u32) -> u32 {
            match offset {
                NV_PMC_ENABLE => self.mc,
                0 => 0x1200_0001,
                x if x == PMU_BASE + PMU_INTERRUPT_CONFIG => self.config,
                x if x == PMU_BASE + FALCON_MAILBOX0 => self.mailbox,
                x if x == PMU_BASE + 0x012c => {
                    (self.data_ports << 12) | (self.code_ports << 8) | (self.secure_cap << 4)
                }
                x if x == PMU_BASE + super::super::falcon::FALCON_HWCFG => {
                    (self.data_limit << 1) | (self.code_limit >> 8)
                }
                x if x == PMU_BASE + 0x01c4 => match self.metadata_select {
                    72 => self.synthetic_arg_root,
                    88 => self.synthetic_table_dst,
                    96 => self.synthetic_script_dst,
                    _ => u32::MAX,
                },
                x if x == PMU_BASE + FALCON_DMACTL => {
                    if self.scrub_clear_at.is_some_and(|at| self.clock >= at) {
                        0
                    } else {
                        PMU_SCRUB_BUSY_MASK
                    }
                }
                _ => u32::MAX,
            }
        }
        fn write32(&mut self, offset: u32, value: u32) {
            self.writes += 1;
            match offset {
                NV_PMC_ENABLE => {
                    if self.fail_cleanup && self.enabled_once && value & PMU_ENABLE_MASK == 0 {
                        return;
                    }
                    self.mc = value;
                    if value & PMU_ENABLE_MASK != 0 {
                        self.enabled_once = true;
                    }
                }
                x if x == PMU_BASE + PMU_INTERRUPT_CONFIG => self.config = value,
                x if x == PMU_BASE + PMU_PENDING_INTERRUPT_CLEAR => assert_eq!(value, u32::MAX),
                x if x == PMU_BASE + FALCON_MAILBOX0 => {
                    if value == DEVINIT_REQUEST_MAILBOX {
                        self.launch_requests += 1;
                        self.mailbox = value;
                    } else {
                        assert_eq!(value, self.mailbox);
                    }
                }
                x if x == PMU_BASE + super::super::falcon::FALCON_BOOTVEC => {
                    assert_eq!(value, 0);
                    self.launch_steps += 1;
                }
                x if x == PMU_BASE + FALCON_DMACTL => {
                    assert_eq!(value, 0);
                    self.launch_steps += 1;
                }
                x if x == PMU_BASE + super::super::falcon::FALCON_CPUCTL => {
                    assert_eq!(value, super::super::falcon::CPUCTL_STARTCPU);
                    self.launch_steps += 1;
                }
                x if x == PMU_BASE + 0x0180 => {
                    assert!(self.imem_control_count < 2);
                    self.imem_control[self.imem_control_count] = value;
                    self.imem_control_count += 1;
                }
                x if x == PMU_BASE + 0x0188 => {
                    assert!(self.imem_tag_count < 2);
                    self.imem_tags[self.imem_tag_count] = value;
                    self.imem_tag_count += 1;
                }
                x if x == PMU_BASE + 0x0184 => {
                    if self.imem_words == 64 {
                        self.code_first_word = value;
                    }
                    if self.imem_words > 64 && value != 0 {
                        self.code_tail_zero = false;
                    }
                    self.imem_words += 1;
                }
                x if x == PMU_BASE + 0x01c0 => {
                    if value & (1 << 24) != 0 {
                        assert!((self.data_control_writes as usize) < self.data_targets.len());
                        self.data_targets[self.data_control_writes as usize] = value & !(1 << 24);
                        self.data_control_writes += 1;
                    } else {
                        self.metadata_select = value;
                        self.metadata_reads += 1;
                    }
                }
                x if x == PMU_BASE + 0x01c4 => {
                    assert!(self.data_count < self.data_words.len());
                    self.data_words[self.data_count] = value;
                    self.data_count += 1;
                }
                x if x == PMU_BASE + PMU_DEVICE_ID => {
                    assert_eq!(value, 0x1200_0001);
                    self.id_written = true;
                }
                _ => panic!("unexpected register write in source contract"),
            }
        }
    }

    impl Gm200ColdPmuHost for TestHost {
        fn monotonic_100ns(&mut self) -> Result<u64, NvStatus> {
            if self.completion_waits != 0 && self.completion_clock_error {
                return Err(NvStatus::STATE_IN_USE);
            }
            Ok(self.clock)
        }
        fn wait_short(&mut self) -> Result<(), NvStatus> {
            if self.fail_short_wait {
                return Err(NvStatus::STATE_IN_USE);
            }
            if !self.constant_clock {
                self.clock += 500;
            }
            Ok(())
        }
        fn wait_completion_poll(&mut self) -> Result<(), NvStatus> {
            self.completion_waits += 1;
            if self.completion_wait_error {
                return Err(NvStatus::STATE_IN_USE);
            }
            if self.completion_clock_regress {
                self.clock -= 1;
            } else if let Some(elapsed) = self.observed_completion_on_wait {
                self.clock += elapsed;
                self.mailbox |= DEVINIT_COMPLETION_BIT;
            } else if !self.constant_clock {
                self.clock += 10_000;
            }
            Ok(())
        }
    }

    #[test]
    fn gm200_scrub_source_contract_preserves_unrelated_engines() {
        let mut host = TestHost::new(Some(1500));
        let before = host.mc & !PMU_ENABLE_MASK;
        let receipt = reset_owned_cold_gm200_pmu(&mut host, ArchFamily::Maxwell2, 0x120).unwrap();
        assert_eq!(receipt.elapsed_100ns, 1500);
        assert_eq!(host.mc & !PMU_ENABLE_MASK, before);
        assert_ne!(host.mc & PMU_ENABLE_MASK, 0);
        assert!(host.id_written);
        assert_eq!(host.config, 4);
    }

    #[test]
    fn gm200_scrub_source_contract_times_out_and_confirms_disable() {
        for constant_clock in [false, true] {
            let mut host = TestHost::new(None);
            host.constant_clock = constant_clock;
            let before = host.mc & !PMU_ENABLE_MASK;
            assert_eq!(
                reset_owned_cold_gm200_pmu(&mut host, ArchFamily::Maxwell2, 0x120),
                Err(Gm200PmuResetError {
                    status: NvStatus::TIMEOUT,
                    cleanup: PmuResetCleanup::DisabledConfirmed
                })
            );
            assert_eq!(host.mc, before);
            assert!(!host.id_written);
        }
    }

    #[test]
    fn gm200_scrub_source_contract_does_not_claim_unverified_cleanup() {
        let mut host = TestHost::new(None);
        host.fail_cleanup = true;
        assert_eq!(
            reset_owned_cold_gm200_pmu(&mut host, ArchFamily::Maxwell2, 0x120),
            Err(Gm200PmuResetError {
                status: NvStatus::TIMEOUT,
                cleanup: PmuResetCleanup::OwnershipMustBeRetained
            })
        );
        assert_ne!(host.mc & PMU_ENABLE_MASK, 0);
        assert!(!host.id_written);
    }

    #[test]
    fn gm200_short_wait_error_aborts_scrub_with_confirmed_disable() {
        let mut host = TestHost::new(None);
        host.fail_short_wait = true;
        assert_eq!(
            reset_owned_cold_gm200_pmu(&mut host, ArchFamily::Maxwell2, 0x120),
            Err(Gm200PmuResetError {
                status: NvStatus::STATE_IN_USE,
                cleanup: PmuResetCleanup::DisabledConfirmed
            })
        );
        assert_eq!(host.mc & PMU_ENABLE_MASK, 0);
        assert!(!host.id_written);
    }

    #[test]
    fn gm200_scrub_source_contract_rejects_other_chip_before_io() {
        let mut host = TestHost::new(None);
        assert_eq!(
            reset_owned_cold_gm200_pmu(&mut host, ArchFamily::Maxwell2, 0x124),
            Err(Gm200PmuResetError {
                status: NvStatus::NOT_SUPPORTED,
                cleanup: PmuResetCleanup::NotAttempted
            })
        );
        assert_eq!(host.writes, 0);
    }

    #[test]
    fn gm200_prepared_application_data_submits_only_the_opaque_declared_words() {
        let rom = crate::gpu::pre_gsp::gm200_devinit::artificial_gm200_devinit_metadata_rom();
        let mut host = TestHost::new(Some(500));
        let mut prepared =
            prepare_owned_cold_gm200_pmu(&mut host, ArchFamily::Maxwell2, 0x120).unwrap();
        assert_eq!(prepared.scrub_receipt().elapsed_100ns, 500);
        assert_eq!(
            prepared
                .submit_owned_devinit_application_data(&rom)
                .unwrap()
                .submitted_bytes,
            16
        );
        assert_eq!(
            prepared.submit_owned_devinit_application_data(&rom),
            Err(NvStatus::STATE_IN_USE)
        );
        assert_eq!(prepared.abort(), Ok(PmuResetCleanup::DisabledConfirmed));
        assert_eq!(
            prepared.submit_owned_devinit_application_data(&rom),
            Err(NvStatus::STATE_IN_USE)
        );
        assert_eq!(host.mc & PMU_ENABLE_MASK, 0);
        assert_eq!(host.data_control_writes, 1);
        assert_eq!(host.data_count, 4);
        assert_eq!(
            host.data_words[..4],
            [0x04030201, 0x08070605, 0x0c0b0a09, 0x100f0e0d]
        );
    }

    #[test]
    fn gm200_prepared_application_data_refuses_unsupported_or_unbounded_before_writes() {
        let mut rom = crate::gpu::pre_gsp::gm200_devinit::artificial_gm200_devinit_metadata_rom();
        let mut host = TestHost::new(Some(0));
        host.data_ports = 0;
        let mut prepared =
            prepare_owned_cold_gm200_pmu(&mut host, ArchFamily::Maxwell2, 0x120).unwrap();
        assert_eq!(
            prepared.submit_owned_devinit_application_data(&rom),
            Err(NvStatus::NOT_SUPPORTED)
        );
        assert_eq!(host.data_control_writes, 0);
        assert_eq!(host.data_count, 0);

        let mut host = TestHost::new(Some(0));
        let mut prepared =
            prepare_owned_cold_gm200_pmu(&mut host, ArchFamily::Maxwell2, 0x120).unwrap();
        rom[0x528..0x52c].copy_from_slice(&252u32.to_le_bytes());
        assert_eq!(
            prepared.submit_owned_devinit_application_data(&rom),
            Err(NvStatus::INVALID_ARGUMENT)
        );
        rom[0x528..0x52c].copy_from_slice(&65u32.to_le_bytes());
        assert_eq!(
            prepared.submit_owned_devinit_application_data(&rom),
            Err(NvStatus::INVALID_ARGUMENT)
        );
        // Failed metadata/capability submission does not consume the owner.
        rom[0x528..0x52c].copy_from_slice(&64u32.to_le_bytes());
        assert_eq!(
            prepared
                .submit_owned_devinit_application_data(&rom)
                .unwrap()
                .submitted_bytes,
            16
        );
        assert_eq!(host.data_control_writes, 1);
        assert_eq!(host.data_count, 4);
    }

    fn artificial_combined_app() -> [u8; 2048] {
        let mut rom = crate::gpu::pre_gsp::gm200_devinit::artificial_gm200_devinit_metadata_rom();
        // Three synthetic argument words within the original 16-byte data span.
        // These tests do not ask the host to read this board argument layout.
        for (at, value) in [(0x638, 128u32), (0x63c, 60), (0x640, 144)] {
            rom[at..at + 4].copy_from_slice(&value.to_le_bytes());
        }
        rom
    }

    #[test]
    fn ordered_bound_imem_submission_preserves_secure_tags_and_documented_padding() {
        let mut rom = artificial_combined_app();
        // Artificial words only; no firmware/application execution.
        rom[0x630..0x634].copy_from_slice(&[17, 18, 19, 20]);
        let mut host = TestHost::new(Some(0));
        let mut prepared =
            prepare_owned_cold_gm200_devinit(&mut host, ArchFamily::Maxwell2, 0x120, &rom).unwrap();
        assert_eq!(
            prepared.submit_application_data(),
            Err(NvStatus::STATE_IN_USE)
        );
        assert_eq!(
            prepared.submit_instruction_image().unwrap(),
            Gm200ImemSubmission {
                boot_bytes: 256,
                secure_code_bytes: 4,
                zero_tail_bytes: 252,
            }
        );
        assert_eq!(
            prepared.submit_instruction_image(),
            Err(NvStatus::STATE_IN_USE)
        );
        assert_eq!(
            prepared.submit_application_data().unwrap().submitted_bytes,
            16
        );
        assert_eq!(prepared.abort(), Ok(PmuResetCleanup::DisabledConfirmed));
        assert_eq!(host.imem_control, [(1 << 24), (1 << 24) | (1 << 28) | 256]);
        assert_eq!(host.imem_tags, [0, 1]);
        assert_eq!(host.imem_words, 128);
        assert_eq!(host.code_first_word, 0x14131211);
        assert!(host.code_tail_zero);
        assert_eq!(host.data_count, 4);
        assert_eq!(host.mc & PMU_ENABLE_MASK, 0);
    }

    #[test]
    fn bound_imem_submission_refuses_missing_secure_capability_or_small_imem() {
        let rom = artificial_combined_app();
        for (secure, limit, expected) in [
            (0, 512, NvStatus::NOT_SUPPORTED),
            (1, 256, NvStatus::INVALID_ARGUMENT),
        ] {
            let mut host = TestHost::new(Some(0));
            host.secure_cap = secure;
            host.code_limit = limit;
            let mut prepared =
                prepare_owned_cold_gm200_devinit(&mut host, ArchFamily::Maxwell2, 0x120, &rom)
                    .unwrap();
            assert_eq!(prepared.submit_instruction_image(), Err(expected));
            assert_eq!(
                prepared.submit_application_data(),
                Err(NvStatus::STATE_IN_USE)
            );
            assert_eq!(prepared.abort(), Ok(PmuResetCleanup::DisabledConfirmed));
            assert_eq!(host.imem_words, 0);
            assert_eq!(host.imem_control_count, 0);
            assert_eq!(host.data_count, 0);
        }
    }

    fn artificial_board_regions() -> [u8; 2048] {
        let mut rom = crate::gpu::pre_gsp::gm200_devinit::artificial_gm200_devinit_metadata_rom();
        // Synthetic initial data span/argument metadata coordinates only.
        rom[0x50c..0x510].copy_from_slice(&64u32.to_le_bytes());
        rom[0x52c..0x530].copy_from_slice(&64u32.to_le_bytes());
        rom[0x196..0x198].copy_from_slice(&5u16.to_le_bytes());
        rom[0x19a..0x19c].copy_from_slice(&9u16.to_le_bytes());
        // Artificial word tails deliberately differ from zero padding.
        rom[0x200..0x208].copy_from_slice(&[21, 22, 23, 24, 25, 26, 27, 28]);
        rom[0x240..0x24c].copy_from_slice(&[31, 32, 33, 34, 35, 36, 37, 38, 39, 40, 41, 42]);
        // These are the same three words the test host reports during readback.
        for (at, value) in [(0x63c, 80u32), (0x64c, 128), (0x654, 144)] {
            rom[at..at + 4].copy_from_slice(&value.to_le_bytes());
        }
        rom
    }

    #[test]
    fn board_region_submission_preserves_full_declared_source_words() {
        let rom = artificial_board_regions();
        let mut host = TestHost::new(Some(0));
        let mut prepared =
            prepare_owned_cold_gm200_devinit(&mut host, ArchFamily::Maxwell2, 0x120, &rom).unwrap();
        assert_eq!(prepared.submit_board_regions(), Err(NvStatus::STATE_IN_USE));
        prepared.submit_instruction_image().unwrap();
        assert_eq!(prepared.submit_board_regions(), Err(NvStatus::STATE_IN_USE));
        prepared.submit_application_data().unwrap();
        assert_eq!(
            prepared.submit_board_regions().unwrap(),
            Gm200BoardRegionSubmission {
                tables_declared_bytes: 5,
                tables_submitted_bytes: 8,
                scripts_declared_bytes: 9,
                scripts_submitted_bytes: 12,
            }
        );
        assert_eq!(prepared.submit_board_regions(), Err(NvStatus::STATE_IN_USE));
        assert_eq!(prepared.abort(), Ok(PmuResetCleanup::DisabledConfirmed));
        assert_eq!(host.metadata_reads, 3);
        assert_eq!(host.data_targets, [64, 128, 144]);
        assert_eq!(host.data_count, 21);
        assert_eq!(
            &host.data_words[16..21],
            &[0x18171615, 0x1c1b1a19, 0x2221201f, 0x26252423, 0x2a292827]
        );
    }

    #[test]
    fn board_region_submission_validates_both_destinations_before_data_writes() {
        let rom = artificial_board_regions();
        for (root, table, script) in [
            (240, 128, 144),
            (80, 128, 132),
            (80, 128, 252),
            (80, 64, 144),
            // Both alternate destinations are otherwise valid and disjoint;
            // readback must still match the exact staged source arguments.
            (80, 160, 176),
        ] {
            let mut host = TestHost::new(Some(0));
            host.synthetic_arg_root = root;
            host.synthetic_table_dst = table;
            host.synthetic_script_dst = script;
            let mut prepared =
                prepare_owned_cold_gm200_devinit(&mut host, ArchFamily::Maxwell2, 0x120, &rom)
                    .unwrap();
            prepared.submit_instruction_image().unwrap();
            prepared.submit_application_data().unwrap();
            assert_eq!(
                prepared.submit_board_regions(),
                Err(NvStatus::INVALID_ARGUMENT)
            );
            assert_eq!(prepared.abort(), Ok(PmuResetCleanup::DisabledConfirmed));
            // Metadata-address selection is not data transfer.
            assert_eq!(host.data_control_writes, 1);
            assert_eq!(host.data_count, 16);
        }
    }

    #[test]
    fn complete_staging_returns_counts_without_launch_and_cannot_repeat() {
        let rom = artificial_board_regions();
        let mut host = TestHost::new(Some(0));
        let mut state =
            prepare_owned_cold_gm200_devinit(&mut host, ArchFamily::Maxwell2, 0x120, &rom).unwrap();
        let receipt = state.stage_all().unwrap();
        assert_eq!(receipt.instructions.zero_tail_bytes, 252);
        assert_eq!(receipt.application.submitted_bytes, 64);
        assert_eq!(
            (
                receipt.board.tables_submitted_bytes,
                receipt.board.scripts_submitted_bytes
            ),
            (8, 12)
        );
        let writes = state.prepared.host.writes;
        assert_eq!(
            state.stage_all(),
            Err(Gm200PmuResetError {
                status: NvStatus::STATE_IN_USE,
                cleanup: PmuResetCleanup::NotAttempted
            })
        );
        assert_eq!(state.prepared.host.writes, writes);
        assert_eq!(state.prepared.host.launch_requests, 0);
        assert_eq!(state.abort(), Ok(PmuResetCleanup::DisabledConfirmed));
    }

    #[test]
    fn failed_staging_aborts_each_phase_and_cannot_resume() {
        let rom = artificial_board_regions();
        for (secure, capacity, script, expected) in [
            (0, 256, 144, NvStatus::NOT_SUPPORTED),
            (1, 32, 144, NvStatus::NOT_SUPPORTED),
            (1, 256, 176, NvStatus::INVALID_ARGUMENT),
        ] {
            let mut host = TestHost::new(Some(0));
            host.secure_cap = secure;
            host.data_limit = capacity;
            host.synthetic_script_dst = script;
            let mut state =
                prepare_owned_cold_gm200_devinit(&mut host, ArchFamily::Maxwell2, 0x120, &rom)
                    .unwrap();
            assert_eq!(
                state.stage_all(),
                Err(Gm200PmuResetError {
                    status: expected,
                    cleanup: PmuResetCleanup::DisabledConfirmed
                })
            );
            assert_eq!(state.prepared.host.mc & PMU_ENABLE_MASK, 0);
            let writes = state.prepared.host.writes;
            assert_eq!(
                state.submit_instruction_image(),
                Err(NvStatus::STATE_IN_USE)
            );
            assert_eq!(state.submit_application_data(), Err(NvStatus::STATE_IN_USE));
            assert_eq!(state.submit_board_regions(), Err(NvStatus::STATE_IN_USE));
            assert_eq!(
                state.stage_all(),
                Err(Gm200PmuResetError {
                    status: NvStatus::STATE_IN_USE,
                    cleanup: PmuResetCleanup::NotAttempted
                })
            );
            assert_eq!(state.prepared.host.writes, writes);
            assert_eq!(state.prepared.host.launch_requests, 0);
            assert!(state.prepared.host.data_control_writes <= 1);
        }
    }

    #[test]
    fn failed_staging_retains_owner_if_disable_unconfirmed() {
        let rom = artificial_board_regions();
        let mut host = TestHost::new(Some(0));
        host.synthetic_script_dst = 176;
        host.fail_cleanup = true;
        let mut state =
            prepare_owned_cold_gm200_devinit(&mut host, ArchFamily::Maxwell2, 0x120, &rom).unwrap();
        assert_eq!(
            state.stage_all(),
            Err(Gm200PmuResetError {
                status: NvStatus::INVALID_ARGUMENT,
                cleanup: PmuResetCleanup::OwnershipMustBeRetained
            })
        );
        assert_ne!(state.prepared.host.mc & PMU_ENABLE_MASK, 0);
        let writes = state.prepared.host.writes;
        assert_eq!(state.submit_board_regions(), Err(NvStatus::STATE_IN_USE));
        assert_eq!(
            state.stage_all(),
            Err(Gm200PmuResetError {
                status: NvStatus::STATE_IN_USE,
                cleanup: PmuResetCleanup::NotAttempted
            })
        );
        assert_eq!(state.prepared.host.writes, writes);
        // Only explicit cleanup retry through the retained owner remains.
        state.prepared.host.fail_cleanup = false;
        assert_eq!(state.abort(), Ok(PmuResetCleanup::DisabledConfirmed));
        assert_eq!(state.prepared.host.mc & PMU_ENABLE_MASK, 0);
        assert_eq!(state.prepared.host.launch_requests, 0);
    }

    #[test]
    fn board_argument_source_mismatch_refuses_before_reset() {
        let mut rom = artificial_board_regions();
        rom[0x654..0x658].copy_from_slice(&132u32.to_le_bytes());
        let mut host = TestHost::new(Some(0));
        assert!(matches!(
            prepare_owned_cold_gm200_devinit(&mut host, ArchFamily::Maxwell2, 0x120, &rom),
            Err(Gm200PmuResetError {
                status: NvStatus::INVALID_ARGUMENT,
                cleanup: PmuResetCleanup::NotAttempted
            })
        ));
        assert_eq!(host.writes, 0);
    }

    #[test]
    fn sealed_launch_source_contract_refuses_incomplete_or_invalid_entry() {
        let rom = artificial_board_regions();
        let mut host = TestHost::new(Some(0));
        let mut state =
            prepare_owned_cold_gm200_devinit(&mut host, ArchFamily::Maxwell2, 0x120, &rom).unwrap();
        {
            // Test-only construction; never a production owner.
            let mut sealed = Gm200AuthenticDevinitLaunch {
                session: &mut state,
            };
            assert_eq!(
                sealed.launch_and_wait(),
                Err(Gm200PmuResetError {
                    status: NvStatus::STATE_IN_USE,
                    cleanup: PmuResetCleanup::NotAttempted,
                })
            );
        }
        assert_eq!(state.abort(), Ok(PmuResetCleanup::DisabledConfirmed));
        assert_eq!(host.launch_requests, 0);
        assert_eq!(host.launch_steps, 0);

        let mut rom = artificial_board_regions();
        rom[0x508..0x50c].copy_from_slice(&256u32.to_le_bytes());
        let mut host = TestHost::new(Some(0));
        assert!(matches!(
            prepare_owned_cold_gm200_devinit(&mut host, ArchFamily::Maxwell2, 0x120, &rom),
            Err(Gm200PmuResetError {
                status: NvStatus::INVALID_ARGUMENT,
                cleanup: PmuResetCleanup::NotAttempted,
            })
        ));
        assert_eq!(host.writes, 0);
        assert_eq!(host.launch_requests, 0);
        assert_eq!(host.launch_steps, 0);
    }

    #[test]
    fn sealed_launch_source_contract_times_out_without_fake_completion() {
        let rom = artificial_board_regions();
        let mut host = TestHost::new(Some(0));
        let mut state =
            prepare_owned_cold_gm200_devinit(&mut host, ArchFamily::Maxwell2, 0x120, &rom).unwrap();
        state.submit_instruction_image().unwrap();
        state.submit_application_data().unwrap();
        state.submit_board_regions().unwrap();
        {
            // Artificial host never executes an application or sets a completion bit.
            let mut sealed = Gm200AuthenticDevinitLaunch {
                session: &mut state,
            };
            assert_eq!(
                sealed.launch_and_wait(),
                Err(Gm200PmuResetError {
                    status: NvStatus::TIMEOUT,
                    cleanup: PmuResetCleanup::DisabledConfirmed,
                })
            );
            assert_eq!(
                sealed.launch_and_wait(),
                Err(Gm200PmuResetError {
                    status: NvStatus::STATE_IN_USE,
                    cleanup: PmuResetCleanup::NotAttempted,
                })
            );
        }
        assert_eq!(host.launch_requests, 1);
        assert_eq!(host.launch_steps, 3);
        assert_eq!(host.completion_waits, 2000);
        assert_eq!(host.mailbox & DEVINIT_COMPLETION_BIT, 0);
        assert_eq!(host.mc & PMU_ENABLE_MASK, 0);
    }

    #[test]
    fn sealed_completion_deadline_accounts_for_delayed_resumption() {
        // A successful wait is not proof of on-time scheduling. Fixture
        // models an observed status, not any real firmware execution.
        for (elapsed, accepted, fail_cleanup) in [
            (DEVINIT_WAIT_100NS - 1, true, false),
            (DEVINIT_WAIT_100NS, true, false),
            (DEVINIT_WAIT_100NS + 1, false, false),
            (DEVINIT_WAIT_100NS + 1, false, true),
        ] {
            let rom = artificial_board_regions();
            let mut host = TestHost::new(Some(0));
            host.observed_completion_on_wait = Some(elapsed);
            let mut state =
                prepare_owned_cold_gm200_devinit(&mut host, ArchFamily::Maxwell2, 0x120, &rom)
                    .unwrap();
            state.stage_all().unwrap();
            // Inject cleanup failure only after the source fixture has staged.
            state.prepared.host.fail_cleanup = fail_cleanup;
            {
                let mut sealed = Gm200AuthenticDevinitLaunch {
                    session: &mut state,
                };
                let result = sealed.launch_and_wait();
                if accepted {
                    assert_eq!(
                        result,
                        Ok(Gm200DevinitObservedCompletion {
                            elapsed_100ns: elapsed
                        })
                    );
                } else {
                    assert_eq!(
                        result,
                        Err(Gm200PmuResetError {
                            status: NvStatus::TIMEOUT,
                            cleanup: if fail_cleanup {
                                PmuResetCleanup::OwnershipMustBeRetained
                            } else {
                                PmuResetCleanup::DisabledConfirmed
                            },
                        })
                    );
                }
                assert_eq!(
                    sealed.launch_and_wait(),
                    Err(Gm200PmuResetError {
                        status: NvStatus::STATE_IN_USE,
                        cleanup: PmuResetCleanup::NotAttempted,
                    })
                );
            }
            assert_eq!(state.prepared.host.completion_waits, 1);
            assert_ne!(state.prepared.host.mailbox & DEVINIT_COMPLETION_BIT, 0);
            assert_eq!(
                state.prepared.host.mc & PMU_ENABLE_MASK != 0,
                accepted || fail_cleanup
            );
            if accepted || fail_cleanup {
                state.prepared.host.fail_cleanup = false;
                assert_eq!(state.abort(), Ok(PmuResetCleanup::DisabledConfirmed));
            }
            assert_eq!(host.mc & PMU_ENABLE_MASK, 0);
        }
    }

    #[test]
    fn sealed_completion_clock_and_wait_errors_abort() {
        for (regress, clock_error, wait_error) in [
            (true, false, false),
            (false, true, false),
            (false, false, true),
        ] {
            let rom = artificial_board_regions();
            let mut host = TestHost::new(Some(0));
            host.clock = 100;
            host.completion_clock_regress = regress;
            host.completion_clock_error = clock_error;
            host.completion_wait_error = wait_error;
            let mut state =
                prepare_owned_cold_gm200_devinit(&mut host, ArchFamily::Maxwell2, 0x120, &rom)
                    .unwrap();
            state.stage_all().unwrap();
            let mut sealed = Gm200AuthenticDevinitLaunch {
                session: &mut state,
            };
            assert_eq!(
                sealed.launch_and_wait(),
                Err(Gm200PmuResetError {
                    status: if regress {
                        NvStatus::TIMEOUT
                    } else {
                        NvStatus::STATE_IN_USE
                    },
                    cleanup: PmuResetCleanup::DisabledConfirmed,
                })
            );
            assert_eq!(host.completion_waits, 1);
            assert_eq!(host.mc & PMU_ENABLE_MASK, 0);
        }
    }

    #[test]
    fn complete_staging_rejects_combined_capacity_before_first_payload_write() {
        // The source application fits DMEM, but one of the projected
        // regions extends beyond the available memory. The normal staged
        // path previously discovered that only after instruction writes.
        let mut rom = artificial_board_regions();
        rom[0x654..0x658].copy_from_slice(&252u32.to_le_bytes());
        let source =
            super::super::gm200_devinit::inspect_gm200_projected_board_geometry(&rom).unwrap();
        assert_eq!(source.required_dmem_end, 264);
        for (code_limit, data_limit, data_ports, expected) in [
            (512, 256, 1, NvStatus::INVALID_ARGUMENT),
            (256, 512, 1, NvStatus::INVALID_ARGUMENT),
            (512, 512, 0, NvStatus::NOT_SUPPORTED),
        ] {
            let mut host = TestHost::new(Some(0));
            host.code_limit = code_limit;
            host.data_limit = data_limit;
            host.data_ports = data_ports;
            let mut state =
                prepare_owned_cold_gm200_devinit(&mut host, ArchFamily::Maxwell2, 0x120, &rom)
                    .unwrap();
            assert_eq!(
                state.stage_all(),
                Err(Gm200PmuResetError {
                    status: expected,
                    cleanup: PmuResetCleanup::DisabledConfirmed
                })
            );
            assert_eq!(host.imem_control_count, 0);
            assert_eq!(host.imem_words, 0);
            assert_eq!(host.data_control_writes, 0);
            assert_eq!(host.data_count, 0);
            assert_eq!(host.metadata_reads, 0);
            assert_eq!(host.mc & PMU_ENABLE_MASK, 0);
        }
    }
}
