use super::*;

fn issue(h: &mut Ahci, idx: usize, byte: u8) {
    let p = &mut h.ports[idx];
    p.ci = 1;
    p.deferred_ci = 1;
    p.sact = 1;
    p.ie = PORT_IS_DHRS | PORT_IS_TFES;
    p.cmd = PORT_CMD_ST | PORT_CMD_FRE;
    p.fb = 128;
    h.ghc |= GHC_IE;
    h.pending_io.push(DeferredIo {
        fd: -1,
        disk_offset: 0,
        buf: vec![byte; 4],
        is_write: false,
        is_flush: false,
        failed: false,
        port_idx: idx,
        slot: 0,
        cmd_hdr_addr: 32,
        prdt_base: 64,
        prdtl: 1,
        total: 4,
        io_backend: None,
    });
}

fn reused_slot(reset: u64, value: u64) {
    let mut ram = [0u8; 512];
    let mut h = Ahci::new(1);
    h.set_guest_memory(ram.as_mut_ptr(), ram.len());
    issue(&mut h, 0, 0x33);
    let stale = h.take_batch();
    h.write(reset, 4, value).unwrap();
    assert_eq!(h.ports[0].deferred_ci, 0);
    if reset == 0x100 + PORT_SCTL {
        h.write(reset, 4, 0).unwrap();
    }
    // Same port, slot, PRDT, command header and FIS area now belong to B.
    ram[64..72].copy_from_slice(&384u64.to_le_bytes());
    ram[76] = 3;
    let before = ram;
    issue(&mut h, 0, 0x77);
    let current = h.take_batch();
    h.complete_batch(stale);
    assert_eq!(&ram[384..388], &before[384..388], "late PRDT DMA");
    assert_eq!(ram, before, "late FIS or PRDBC");
    let p = &h.ports[0];
    assert_eq!(
        (p.ci, p.deferred_ci, p.sact, p.pending_dhrs, p.is),
        (1, 1, 1, 0, 0)
    );
    assert!(!h.irq_raised());
    assert_eq!(h.diag_completions, 0);
    h.complete_batch(current);
    assert_eq!(&ram[384..388], &[0x77; 4]);
    assert_eq!(ram[36], 4);
    assert_eq!(ram[192], FIS_TYPE_REG_D2H);
    assert!(h.irq_raised());
    assert_eq!(h.diag_completions, 1);
}

#[test]
fn hba_reset_reused_slot() {
    reused_slot(HBA_GHC, GHC_HR.into());
}
#[test]
fn comreset_reused_slot() {
    reused_slot(0x100 + PORT_SCTL, 1);
}
#[test]
fn command_engine_stop_reused_slot() {
    reused_slot(0x100 + PORT_CMD, 0);
}

#[test]
fn port_reset_keeps_other_ports_and_drops_queued_commands() {
    let mut ram = [0u8; 512];
    let mut h = Ahci::new(2);
    h.set_guest_memory(ram.as_mut_ptr(), ram.len());
    issue(&mut h, 0, 1);
    issue(&mut h, 1, 2);
    let mut batch = h.take_batch();
    batch.requests[0].failed = true;
    h.write(0x100 + PORT_SCTL, 4, 1).unwrap();
    h.complete_batch(batch);
    assert_eq!(h.is, 2);
    assert_eq!(h.ports[0].is, 0);
    assert_eq!(h.ports[1].pending_dhrs, 1);
    assert_eq!(h.diag_completions, 1);
    h.write(0x100 + PORT_CI, 4, 1).unwrap();
    assert_eq!(h.ports[0].ci, 0);
    h.write(HBA_GHC, 4, GHC_HR.into()).unwrap();
    assert_eq!(h.ports[0].sctl, 0);
    issue(&mut h, 0, 3);
    issue(&mut h, 1, 4);
    h.write(0x100 + PORT_CMD, 4, 0).unwrap();
    let remaining = h.take_batch();
    assert_eq!(remaining.requests.len(), 1);
    assert_eq!(remaining.requests[0].port_idx, 1);
    h.complete_batch(remaining);
    assert_eq!(h.is, 2);
}

#[test]
fn stale_completion_after_new_completion_preserves_guest_ack() {
    let mut ram = [0u8; 512];
    let mut h = Ahci::new(1);
    h.set_guest_memory(ram.as_mut_ptr(), ram.len());
    issue(&mut h, 0, 1);
    let stale = h.take_batch();
    h.write(HBA_GHC, 4, GHC_HR.into()).unwrap();
    issue(&mut h, 0, 2);
    let current = h.take_batch();
    h.complete_batch(current);
    h.write(0x100 + PORT_IS, 4, PORT_IS_DHRS.into()).unwrap();
    h.write(HBA_IS, 4, 1).unwrap();
    h.clear_irq();
    ram.fill(0xa5);
    h.complete_batch(stale);
    assert_eq!(ram, [0xa5; 512]);
    assert_eq!(h.ports[0].pending_dhrs, 0);
    assert_eq!(h.is, 0);
    assert!(!h.irq_raised());
    assert_eq!(h.diag_completions, 1);
}
