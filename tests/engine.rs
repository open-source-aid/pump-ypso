//! The engine driven directly, completion by completion: every branch of
//! every command, and the answers a pump can give that an ordinary session
//! never produces.
//!
//! Here the device is a script, so a malformed frame, a log that keeps
//! growing under the read, a clock crossing midnight or a counter another app
//! has already moved can be delivered at the exact step that makes it
//! interesting.

#![cfg(feature = "sim")]
#![cfg_attr(
    not(all(feature = "delivery", feature = "opn")),
    allow(dead_code, unused_imports)
)]

mod e2e_support;

use std::collections::VecDeque;
use std::time::Duration;

use e2e_support::*;
use pump_shared::{
    Action, Basal, BasalProfile, BasalRate, BasalSegment, BleOp, BleResult, Bolus, Command,
    Completion, CompletionError, Driver, EngineState, Event, Extended, Failure, Notification, OpId,
    Outcome, Percent, PumpMode, PumpStatus, Refusal, Report, Secret, Sequence, Slot, TempBasalRate,
    Timestamp, Uuid,
};
use pump_ypso::protocol::{setting, uuids, NONCE_LEN};
use pump_ypso::sim::{crc16, YpsoSim};
use pump_ypso::{Crypto, Frames, DRIVER};
use tester_harness::{Fault, SimDevice};

const DOSES: [Uuid; 3] = [
    uuids::START_STOP_BOLUS,
    uuids::START_STOP_TBR,
    uuids::SETTING_VALUE,
];

#[derive(Debug)]
struct Pump {
    sim: YpsoSim,
    deaf: bool,
    answer: Option<(Uuid, Vec<u8>)>,
    raw: Option<(Uuid, Vec<u8>)>,
    refuse: Option<(Uuid, u8)>,
    grow: VecDeque<usize>,
    tx: VecDeque<Vec<u8>>,
}

impl Pump {
    fn new(sim: YpsoSim) -> Self {
        Self {
            sim,
            deaf: false,
            answer: None,
            raw: None,
            refuse: None,
            grow: VecDeque::new(),
            tx: VecDeque::new(),
        }
    }

    fn seal(&mut self, plaintext: &[u8]) -> BleResult {
        self.sim.pump_counter += 1;
        let sealed = Crypto::new(self.sim.key.unwrap())
            .seal(
                plaintext,
                self.sim.reboot,
                self.sim.pump_counter,
                &[3; NONCE_LEN],
            )
            .unwrap();
        self.tx = Frames::split(&sealed).unwrap().into();
        BleResult::Data(self.tx.pop_front().unwrap())
    }
}

impl SimDevice for Pump {
    fn handle(&mut self, op: &BleOp, now: Timestamp) -> BleResult {
        match op {
            BleOp::Read { characteristic, .. } => {
                if let Some((_, bytes)) = self.raw.as_ref().filter(|(c, _)| c == characteristic) {
                    return BleResult::Data(bytes.clone());
                }
                if let Some((_, plaintext)) =
                    self.answer.clone().filter(|(c, _)| c == characteristic)
                {
                    return self.seal(&plaintext);
                }
                if *characteristic == uuids::EXTENDED_READ {
                    if let Some(frame) = self.tx.pop_front() {
                        return BleResult::Data(frame);
                    }
                }
                if *characteristic == uuids::EVENT_ENTRY_VALUE {
                    for _ in 0..self.grow.pop_front().unwrap_or(0) {
                        self.sim.events.push(0, 16, [0; 3]);
                    }
                }
            }
            BleOp::Write { characteristic, .. } if self.deaf && DOSES.contains(characteristic) => {
                return BleResult::Done;
            }
            BleOp::Write { characteristic, .. } => {
                if let Some((_, code)) = self.refuse.filter(|(c, _)| c == characteristic) {
                    return BleResult::Status(code);
                }
            }
            _ => {}
        }
        self.sim.handle(op, now)
    }
}

fn pump() -> Pump {
    Pump::new(sim())
}

fn read_all() -> Command {
    Command::ReadHistory {
        after: Sequence::new(0),
        limit: None,
    }
}

fn extended(milli: u32) -> Command {
    Command::ExtendedBolus {
        amount: units(milli),
        duration: Duration::from_secs(3600),
    }
}

fn absolute(milli: u32) -> Command {
    Command::TempBasal {
        rate: TempBasalRate::Absolute(BasalRate::from_milliunits_per_hour(milli)),
        duration: Duration::from_secs(1800),
    }
}

fn entry(kind: u8, index: u16) -> Vec<u8> {
    let mut bytes = 0u32.to_le_bytes().to_vec();
    bytes.push(kind);
    bytes.extend([0; 6]);
    bytes.extend(1u32.to_le_bytes());
    bytes.extend(index.to_le_bytes());
    let crc = crc16(&bytes);
    bytes.extend(crc.to_le_bytes());
    bytes
}

fn record(kind: u8, sequence: u32) -> Vec<u8> {
    let mut bytes = 0u32.to_le_bytes().to_vec();
    bytes.push(kind);
    bytes.extend([0; 6]);
    bytes.extend(sequence.to_le_bytes());
    bytes.extend(0u16.to_le_bytes());
    let crc = crc16(&bytes);
    bytes.extend(crc.to_le_bytes());
    bytes
}

// A delivery record is rewritten in place when it finishes: the pump keeps its
// slot, timestamp and sequence and only swaps the payload from in-progress to
// complete. If the reported cursor were allowed to reach a still-running record,
// the completion would later read as `<= cursor` and no longer running, the walk
// would stop on it, and the finished dose would vanish from the history — the
// host would under-count insulin and could redose over it.
#[test]
fn a_delivery_rewritten_in_place_after_its_sequence_is_still_reported() {
    let mut run = Run::new(log_of(1), &Blob::default());

    // In progress at sequence 7 (kind 1 = extended bolus, still running).
    run.harness.device.answer = Some((uuids::EVENT_ENTRY_VALUE, record(1, 7)));
    let (entries, newest) = run.history_page(0, None);
    assert_eq!(entries.len(), 1);
    // The reported cursor stays strictly below the still-running record.
    assert!(newest.get() & 0xFFFF < 7);

    // It completes in place: same sequence 7, now kind 3 (complete).
    run.harness.device.answer = Some((uuids::EVENT_ENTRY_VALUE, record(3, 7)));
    let (entries, _) = run.history_page(newest.get(), None);
    assert_eq!(entries.len(), 1, "the finished dose must still be reported");
}

#[cfg(feature = "delivery")]
#[test]
fn a_pump_that_cannot_deliver_refuses_the_dose() {
    let mut run = Run::new(sim(), &Blob::default());
    run.status();
    run.harness.device.reservoir = 0;
    assert_eq!(
        run.run(Command::Bolus {
            amount: units(1_000)
        }),
        Outcome::Failed(Failure::Status(0x87))
    );
    run.harness.device.reservoir = 10_000;
    let now = run.harness.now;
    run.harness.device.stop(now);
    assert_eq!(run.status().therapy.mode, PumpMode::Suspended);
    assert_eq!(
        run.run(Command::Bolus {
            amount: units(1_000)
        }),
        Outcome::Refused(Refusal::NotRunning)
    );
}

#[cfg(feature = "delivery")]
#[test]
fn an_unconfirmed_dose_is_unknown() {
    let mut run = Run::new(pump(), &Blob::default());
    run.status();
    run.harness.device.deaf = true;
    assert_eq!(run.run(absolute(3_000)), Outcome::Unknown);
    run.harness.device.deaf = false;
    assert_eq!(run.run(extended(2_000)), Outcome::Completed(Report::Done));
    run.harness.device.deaf = true;
    assert_eq!(run.run(Command::CancelExtendedBolus), Outcome::Unknown);
    run.harness.device.deaf = false;
    assert_eq!(
        run.run(Command::CancelExtendedBolus),
        Outcome::Completed(Report::Done)
    );
    run.harness.device.deaf = true;
    assert_eq!(
        run.run(Command::Bolus { amount: units(500) }),
        Outcome::Unknown
    );
    // A rate bolus whose micro-doses "succeed" but never reach history waits out
    // the settle retries and still finds nothing, so it stays Unknown.
    assert_eq!(
        run.run(Command::RateBolus {
            amount: units(500),
            duration: Duration::from_secs(120),
        }),
        Outcome::Unknown
    );
    assert_eq!(run.run(extended(2_000)), Outcome::Unknown);
    let profile = BasalProfile::new(vec![BasalSegment {
        start: Duration::ZERO,
        rate: BasalRate::from_milliunits_per_hour(900),
    }])
    .unwrap();
    assert_eq!(
        run.run(Command::SetBasalProfile { profile }),
        Outcome::Unknown
    );
}

fn log_of(count: usize) -> Pump {
    let mut pump = pump();
    for _ in 0..count {
        pump.sim.events.push(0, 16, [0; 3]);
    }
    pump
}

#[test]
fn skips_corrupt_entries_without_failing_the_history() {
    let mut run = Run::new(log_of(4), &Blob::default());
    let mut corrupt = entry(16, 0);
    corrupt[18] ^= 0xFF;
    run.harness.device.answer = Some((uuids::EVENT_ENTRY_VALUE, corrupt));
    assert!(matches!(
        run.run(read_all()),
        Outcome::Completed(Report::History { entries, .. }) if entries.is_empty()
    ));
}

#[test]
fn a_record_dated_after_the_host_clock_is_dropped_but_a_past_one_survives() {
    // Host wall clock at the epoch: a record stamped year 2000 then reads far in
    // the future and must not reach the host's dose store, where it could not
    // self-correct.
    let mut run = Run::new(log_of(1), &Blob::default());
    run.status();
    run.engine
        .handle_wall_clock(pump_shared::UtcTime::from_unix_millis(0));
    run.harness.device.answer = Some((uuids::EVENT_ENTRY_VALUE, record(9, 7)));
    assert!(run.history(0).is_empty());

    // Host wall clock far ahead: the same record is safely in the past, kept.
    let mut run = Run::new(log_of(1), &Blob::default());
    run.status();
    run.engine
        .handle_wall_clock(pump_shared::UtcTime::from_unix_millis(4_000_000_000_000));
    run.harness.device.answer = Some((uuids::EVENT_ENTRY_VALUE, record(9, 7)));
    assert_eq!(run.history(0).len(), 1);
}

#[test]
fn restarts_once_when_the_log_grows_then_settles() {
    let mut run = Run::new(log_of(4), &Blob::default());
    run.harness.device.grow = [0, 1].into();
    let sequences: Vec<_> = run
        .history(0)
        .iter()
        .map(|e| e.sequence.get() & 0xFFFF)
        .collect();
    assert_eq!(sequences, [5, 4, 3, 2, 1]);
}

#[test]
fn a_bound_returns_the_newest_window_and_still_reports_the_true_newest() {
    let mut run = Run::new(log_of(5), &Blob::default());
    let (full, full_newest) = run.history_page(0, None);
    let (page, page_newest) = run.history_page(0, Some(2));
    // The whole log is more than the bound, and the bound keeps exactly its two
    // newest entries, in the same newest-first order as the full read.
    assert!(full.len() > 2);
    assert_eq!(
        page.iter().map(|e| e.sequence).collect::<Vec<_>>(),
        full[..2].iter().map(|e| e.sequence).collect::<Vec<_>>()
    );
    // `newest` is the pump's current newest sequence, independent of the bound:
    // the same on the bounded page as on the full read, and equal to the newest
    // entry it returns.
    assert_eq!(full_newest, full[0].sequence);
    assert_eq!(page_newest, full_newest);
}

#[test]
fn a_log_that_keeps_moving_is_tolerated_not_failed() {
    let mut run = Run::new(log_of(4), &Blob::default());
    run.harness.device.answer = Some((uuids::EVENT_ENTRY_VALUE, entry(16, 7)));
    assert_eq!(run.history(0).len(), 1);
    let mut run = Run::new(log_of(4), &Blob::default());
    run.harness.device.grow = [0, 1, 1, 1, 1, 1].into();
    assert!(matches!(
        run.run(read_all()),
        Outcome::Completed(Report::History { .. })
    ));
}

#[test]
fn a_value_0x84_past_the_fill_ends_the_log_without_failing() {
    let mut pump = log_of(2);
    pump.sim.events.capacity = Some(12);
    let mut run = Run::new(pump, &Blob::default());
    assert_eq!(run.history(0).len(), 2);
}

#[test]
fn stops_at_the_end_of_the_log_when_the_count_is_its_capacity() {
    let mut pump = pump();
    pump.sim.events.push(0, 16, [0; 3]);
    let capacity = [10i32.to_le_bytes(), (!10i32).to_le_bytes()].concat();
    pump.answer = Some((uuids::EVENT_ENTRY_COUNT, capacity));
    let mut run = Run::new(pump, &Blob::default());
    assert_eq!(run.history(0).len(), 1);
}

#[test]
fn an_older_history_service_selects_entries_by_a_bare_index() {
    let mut pump = sim();
    pump.versions.history = "1.1".into();
    pump.events.push(0, 16, [0; 3]);
    pump.events.push(0, 16, [0; 3]);
    let mut run = Run::new(pump, &Blob::default());
    for _ in 0..2 {
        assert_eq!(run.history(0).len(), 2);
    }
}

#[test]
fn waits_out_the_basal_window_on_older_control_services() {
    let mut pump = sim();
    pump.versions.control = "1.2".into();
    pump.clock = NOON - 60 + 175;
    let mut run = Run::new(pump, &Blob::default());
    run.status();
    let start = run.harness.now;
    if cfg!(feature = "delivery") {
        assert_eq!(run.run(absolute(1_200)), Outcome::Completed(Report::Done));
        assert!(run.harness.now.as_millis() - start.as_millis() >= 5_000);
    }
    run.engine
        .handle_wall_clock(pump_shared::UtcTime::from_unix_millis(
            (NOON as u64 + Y2K + 3600) * 1000,
        ));
    assert_eq!(
        run.run(Command::SyncClock),
        Outcome::Completed(Report::Done)
    );
}

#[test]
fn rereads_the_clock_just_after_midnight() {
    let mut pump = sim();
    pump.clock = 9497 * 86_400 - 115;
    let mut run = Run::new(pump, &Blob::default());
    assert!(matches!(
        run.run(Command::ReadClock),
        Outcome::Completed(Report::Clock(_))
    ));
}

#[test]
fn refuses_malformed_replies() {
    for (characteristic, bytes, command) in [
        (uuids::SYSTEM_DATE, vec![0xFF; 4], Command::ReadClock),
        (uuids::GET_SYSTEM_STATUS, vec![1], Command::Status),
        (uuids::GET_BOLUS_STATUS, vec![0; 44], Command::Status),
    ] {
        let mut run = Run::new(pump(), &Blob::default());
        run.status();
        run.harness.device.answer = Some((characteristic, bytes));
        assert_eq!(run.run(command), Outcome::Failed(Failure::Protocol));
    }
    let mut run = Run::new(pump(), &Blob::default());
    run.status();
    run.harness.device.raw = Some((uuids::GET_SYSTEM_STATUS, vec![0x00]));
    assert_eq!(run.run(Command::Status), Outcome::Failed(Failure::Protocol));
    run.harness.device.raw = None;
    let mut run = Run::new(sim(), &Blob::default());
    run.status();
    run.harness.device.key = Some([1; 32]);
    assert_eq!(
        run.run(Command::Status),
        Outcome::Failed(Failure::KeyRejected)
    );
    assert_eq!(run.engine.state(), EngineState::KeyRejected);
}

#[test]
fn a_stale_read_counter_is_adopted_not_refused() {
    let mut run = Run::new(sim(), &Blob::default());
    run.status();
    run.harness.device.pump_counter = 0;
    assert!(matches!(
        run.run(Command::Status),
        Outcome::Completed(Report::Status(_))
    ));
}

#[test]
fn a_combined_bolus_front_load_reports_through_the_second_immediate_pair() {
    let mut bytes = vec![1];
    bytes.extend([0; 12]);
    bytes.push(1);
    for field in [77i32, 100, 600, 100, 250, 0, 60] {
        bytes.extend(field.to_le_bytes());
    }
    let crc = crc16(&bytes);
    bytes.extend(crc.to_le_bytes());
    let mut run = Run::new(pump(), &Blob::default());
    run.status();
    run.harness.device.answer = Some((uuids::GET_BOLUS_STATUS, bytes));
    let therapy = run.status().therapy;
    assert_eq!(
        therapy.bolus,
        Bolus::Immediate {
            requested: units(2_500),
            delivered: units(1_000),
        }
    );
    assert_eq!(
        therapy.extended,
        Extended::Running {
            amount: units(6_000),
            duration: Duration::from_secs(3600),
        }
    );
}

#[test]
fn refuses_a_pump_that_is_not_the_session_one() {
    let mut pump = sim();
    pump.settings.insert(setting::SERIAL_NUMBER_LOWER, 1);
    let mut run = Run::new(pump, &Blob::default());
    assert_eq!(run.run(Command::Status), Outcome::Failed(Failure::Protocol));
    let mut pump = sim();
    pump.versions.pump_base = "0.9".into();
    let mut run = Run::new(pump, &Blob::default());
    assert_eq!(run.run(Command::Status), Outcome::Failed(Failure::Protocol));
}

#[test]
fn walks_the_credential_ladder() {
    let wrong = (b"O2".to_vec(), [1; 16]);
    for (credentials, ok) in [
        (vec![wrong.clone(), (b"O2".to_vec(), PASSWORD)], true),
        (vec![wrong.clone()], false),
        (vec![(b"P1".to_vec(), PASSWORD)], true),
        (vec![(b"X1".to_vec(), PASSWORD)], true),
    ] {
        let blob = Blob {
            credentials,
            ..Blob::default()
        };
        let mut run = Run::new(sim(), &blob);
        let outcome = run.run(Command::Status);
        assert_eq!(matches!(outcome, Outcome::Completed(_)), ok, "{outcome:?}");
    }
    let mut run = Run::new(sim(), &Blob::default());
    let at = run.harness.transcript.len() + 8;
    run.harness.faults.insert(at, Fault::BleStatus(0x05));
    assert_eq!(
        run.run(Command::Status),
        Outcome::Failed(Failure::Status(0x05))
    );
}

#[cfg(feature = "delivery")]
#[test]
fn observes_what_the_pump_is_doing() {
    let mut run = Run::new(sim(), &Blob::default());
    run.status();
    run.run(absolute(0));
    run.run(extended(3_000));
    run.engine
        .submit(Command::Bolus {
            amount: units(10_000),
        })
        .unwrap();
    run.harness
        .advance(run.engine.as_mut(), Duration::from_secs(5))
        .unwrap();
    run.restart();
    let therapy = run.status().therapy;
    assert!(matches!(
        therapy.basal,
        Basal::Temporary {
            rate: TempBasalRate::Percent(percent),
            ..
        } if percent == Percent::new(0)
    ));
    assert!(matches!(therapy.bolus, Bolus::Immediate { .. }));
    assert_eq!(
        therapy.extended,
        Extended::Running {
            amount: units(3_000),
            duration: Duration::from_secs(3600)
        }
    );
    assert_eq!(run.status().therapy.extended, therapy.extended);
}

#[test]
fn an_unknown_bolus_step_falls_back_to_the_default() {
    let mut pump = sim();
    pump.settings.insert(setting::BOLUS_STEP_SELECTION, 7);
    let mut run = Run::new(pump, &Blob::default());
    run.status();
    let info = run
        .harness
        .events
        .iter()
        .find_map(|e| match e {
            Event::DeviceInfo(info) => Some(info.clone()),
            _ => None,
        })
        .unwrap();
    assert_eq!(info.limits.bolus.min, units(100));
}

#[test]
fn a_missing_or_unreadable_session_leaves_the_engine_unpaired() {
    let corrupt = {
        let mut bytes = Blob::default().encode();
        bytes[10] ^= 1;
        bytes
    };
    for store in [None, Some(corrupt)] {
        let mut h = harness(sim(), &Blob::default());
        h.store.remove(&Slot::Session);
        if let Some(bytes) = store {
            h.store.insert(Slot::Session, bytes);
        }
        let mut run = Run {
            harness: h,
            engine: engine(),
        };
        run.settle();
        assert_eq!(run.engine.state(), EngineState::Unpaired);
        run.engine.handle_link_lost();
    }
    for step in 1..=4 {
        let mut h = harness(sim(), &Blob::default());
        h.faults.insert(step, Fault::HostFails);
        let mut run = Run {
            harness: h,
            engine: engine(),
        };
        run.settle();
        assert_eq!(run.engine.state(), EngineState::Unpaired);
    }
}

#[test]
fn keeps_the_host_contract() {
    let mut engine = engine();
    assert_eq!(engine.state(), EngineState::Loading);
    assert_eq!(
        engine.handle_completion(OpId::new(99), Completion::Stored),
        Err(CompletionError::NotPending)
    );
    let load = engine.poll_action().unwrap();
    assert_eq!(
        engine.handle_completion(load.id(), Completion::Stored),
        Err(CompletionError::Mismatch)
    );
    engine
        .handle_completion(
            load.id(),
            Completion::Loaded(Some(Blob::default().encode())),
        )
        .unwrap();
    let unwrap = engine.poll_action().unwrap();
    engine
        .handle_completion(
            unwrap.id(),
            Completion::Secret(Secret::new(Blob::default().encode())),
        )
        .unwrap();
    for _ in 0..2 {
        let load = engine.poll_action().unwrap();
        engine
            .handle_completion(load.id(), Completion::Loaded(None))
            .unwrap();
    }
    assert_eq!(engine.state(), EngineState::Paired);
    engine.therapy_mut().mode = PumpMode::Running;
    let first = engine.submit(Command::Status).unwrap();
    let connect = engine.poll_action().unwrap();
    assert!(matches!(connect, Action::Ble { .. }));
    engine
        .handle_completion(connect.id(), Completion::Failed)
        .unwrap();
    let queued: Vec<_> = (0..6).map(|_| engine.submit(Command::Status)).collect();
    assert!(queued[..5].iter().all(Result::is_ok));
    assert_eq!(queued[5], Err(pump_shared::SubmitError::QueueFull));
    let stop = engine.stop();
    engine.handle_link_lost();
    engine.handle_notification(pump_shared::Notification {
        service: uuids::CONTROL_SERVICE,
        characteristic: uuids::CONTROL_NOTIFY,
        data: vec![],
    });
    let finished: Vec<_> = std::iter::from_fn(|| engine.poll_event())
        .filter_map(|event| match event {
            Event::Finished { id, outcome } => Some((id, outcome)),
            _ => None,
        })
        .collect();
    assert_eq!(finished[0], (first, Outcome::Failed(Failure::Protocol)));
    assert_eq!(finished.len(), 6);
    assert!(finished[1..]
        .iter()
        .all(|(_, o)| *o == Outcome::Refused(Refusal::Busy)));
    assert!(!finished.iter().any(|(id, _)| *id == stop));
    assert_eq!(engine.poll_timeout(), None);
    engine.handle_timeout(Timestamp::from_millis(5));
    assert!(engine.poll_action().is_some());
}

#[test]
fn a_stop_before_anything_was_written_refuses_the_command() {
    let mut run = Run::new(sim(), &Blob::default());
    let id = run.engine.submit(Command::Status).unwrap();
    let stop = run.engine.stop();
    run.settle();
    assert_eq!(run.outcome(id), Some(Outcome::Refused(Refusal::Busy)));
    assert_eq!(run.outcome(stop), Some(Outcome::Completed(Report::Done)));
    assert_eq!(run.engine.therapy().bolus, Bolus::Idle);
}

#[test]
fn a_lost_link_is_reconnected() {
    let mut run = Run::new(sim(), &Blob::default());
    run.status();
    run.engine.handle_link_lost();
    let before = run.harness.transcript.len();
    run.status();
    assert!(run.harness.transcript[before].contains("Connect"));
}

#[test]
fn describes_the_driver() {
    let info = DRIVER.info();
    assert_eq!(info.id, "ypso");
    assert!(info.is_compatible());
    assert_eq!(info.has_feature("delivery"), cfg!(feature = "delivery"));
    assert_eq!(info.has_feature("opn"), cfg!(feature = "opn"));
    assert!(info.accepts(pump_shared::CommandKind::Stop));
    assert_eq!(
        info.accepts(pump_shared::CommandKind::Bolus),
        cfg!(feature = "delivery")
    );
    // Pure polling listens to nothing; `diag` adds the one notification it captures.
    assert_eq!(
        info.listened().count(),
        if cfg!(feature = "diag") { 1 } else { 0 }
    );
    assert_eq!(
        info.variants.len(),
        if cfg!(feature = "opn") { 2 } else { 1 }
    );
    let other = pump_shared::Advertisement {
        address: pump_shared::Address::new(MAC),
        name: Some("Other"),
        service_uuids: &[],
        manufacturer: None,
        rssi: -50,
    };
    assert!(DRIVER.matches(&other).is_none());
    assert_eq!(format!("{:?}", DRIVER), "Ypso");
}

#[test]
fn a_failure_while_learning_the_epoch_ends_the_command() {
    for gap in 1..=12 {
        let mut run = Run::new(sim(), &Blob::default());
        run.status();
        let first = run.harness.transcript.len() + 1;
        for at in first..first + 6 {
            run.harness.faults.insert(at, Fault::BleStatus(0x8B));
        }
        run.harness
            .faults
            .insert(first + 6 + gap, Fault::BleTimeout);
        let id = run.submit(Command::ReadBasalProfile);
        assert!(run.outcome(id).is_some());
    }
}

#[cfg(all(feature = "opn", feature = "delivery"))]
#[test]
fn an_opn_pump_takes_an_immediate_bolus_only() {
    let mut pump = opn();
    pump.versions.pump_base = "1.0".into();
    let mut run = Run::new(pump, &Blob::opn());
    run.status();
    assert_eq!(
        run.run(Command::Bolus {
            amount: units(1_000)
        }),
        Outcome::Completed(Report::Delivered(units(1_000)))
    );
    assert_eq!(
        run.run(extended(2_000)),
        Outcome::Refused(Refusal::Unsupported)
    );
    assert_eq!(
        run.run(Command::CancelExtendedBolus),
        Outcome::Completed(Report::Done)
    );
}

fn basal_max<D: SimDevice>(run: &Run<D>) -> BasalRate {
    run.harness
        .events
        .iter()
        .find_map(|e| match e {
            Event::DeviceInfo(info) => Some(info.limits.basal.max),
            _ => None,
        })
        .unwrap()
}

#[test]
fn a_negative_basal_cap_leaves_the_pump_maximum_in_place() {
    let mut pump = sim();
    pump.settings.insert(setting::BASAL_RATE_CAP, -1);
    pump.settings.insert(setting::BASAL_RATE_MAX, 2_000);
    let mut run = Run::new(pump, &Blob::default());
    run.status();
    assert_eq!(basal_max(&run), BasalRate::from_milliunits_per_hour(20_000));
}

#[test]
fn the_basal_cap_clamps_below_the_pump_maximum() {
    let mut pump = sim();
    pump.settings.insert(setting::BASAL_RATE_CAP, 1_000);
    pump.settings.insert(setting::BASAL_RATE_MAX, 2_500);
    let mut run = Run::new(pump, &Blob::default());
    run.status();
    assert_eq!(basal_max(&run), BasalRate::from_milliunits_per_hour(10_000));
}

#[test]
fn a_zero_basal_cap_is_a_literal_zero_ceiling() {
    let mut pump = sim();
    pump.settings.insert(setting::BASAL_RATE_CAP, 0);
    let mut run = Run::new(pump, &Blob::default());
    run.status();
    assert_eq!(basal_max(&run), BasalRate::from_milliunits_per_hour(0));
}

#[test]
fn no_reported_basal_limits_means_no_ceiling() {
    let mut pump = sim();
    pump.settings.insert(setting::BASAL_RATE_CAP, -1);
    pump.settings.insert(setting::BASAL_RATE_MIN, -1);
    pump.settings.insert(setting::BASAL_RATE_MAX, -1);
    let mut run = Run::new(pump, &Blob::default());
    run.status();
    assert!(basal_max(&run) >= BasalRate::from_milliunits_per_hour(1_000_000));
}

#[test]
fn a_clock_sync_near_midnight_does_not_fall_a_day_behind() {
    let mut pump = sim();
    pump.clock = 824_000_000;
    let mut run = Run::new(pump, &Blob::default());
    run.status();
    let midnight = 20_500 * 86_400u64;
    run.engine
        .handle_wall_clock(pump_shared::UtcTime::from_unix_millis(
            (midnight + 86_397) * 1000,
        ));
    assert_eq!(
        run.run(Command::SyncClock),
        Outcome::Completed(Report::Done)
    );
    let clock = match run.run(Command::ReadClock) {
        Outcome::Completed(Report::Clock(time)) => time.local_seconds(),
        other => panic!("{other:?}"),
    };
    assert!(clock >= midnight + 86_400, "stuck before midnight: {clock}");
    assert!(
        clock % 86_400 < 3_600,
        "not just after midnight: {}",
        clock % 86_400
    );
}

#[cfg(feature = "delivery")]
#[test]
fn a_temp_basal_the_pump_reports_already_running_is_busy() {
    let mut run = Run::new(pump(), &Blob::default());
    run.status();
    run.harness.device.refuse = Some((uuids::START_STOP_TBR, 0xB0));
    assert_eq!(run.run(absolute(1_200)), Outcome::Refused(Refusal::Busy));
}

#[cfg(feature = "delivery")]
#[test]
fn an_unconfirmed_absolute_temp_basal_is_unknown() {
    let mut run = Run::new(pump(), &Blob::default());
    run.status();
    run.harness.device.deaf = true;
    assert_eq!(run.run(absolute(3_000)), Outcome::Unknown);
}

#[cfg(feature = "delivery")]
#[test]
fn clearing_a_temp_basal_before_an_unconfirmed_one_is_unknown() {
    // A running 0% TBR is left by the first absolute temp basal; the second must
    // clear it first. When the clear succeeds but the new dose cannot be confirmed
    // the outcome is unknown, not a silent success.
    let mut run = Run::new(pump(), &Blob::default());
    run.status();
    assert_eq!(run.run(absolute(1_200)), Outcome::Completed(Report::Done));
    run.harness.device.deaf = true;
    assert_eq!(run.run(absolute(820)), Outcome::Unknown);
}

#[cfg(feature = "delivery")]
#[test]
fn a_suspend_that_cannot_read_the_running_tbr_surfaces_the_failure() {
    let mut run = Run::new(pump(), &Blob::default());
    run.status();
    // The status read that checks for a maintained 0% to keep fails; the failure
    // is surfaced, not swallowed into a silent re-lay.
    run.harness.device.answer = Some((uuids::GET_SYSTEM_STATUS, vec![0u8; 5]));
    assert!(matches!(
        run.run(absolute(0)),
        Outcome::Failed(_) | Outcome::Unknown
    ));
}

#[cfg(feature = "delivery")]
#[test]
fn a_running_0pct_tbr_is_kept_not_relaid_while_it_covers_the_bolus() {
    let mut run = Run::new(pump(), &Blob::default());
    // Setting 120 = 0 pads the 0% to window + 15, so it keeps covering the bolus
    // across a cycle rather than being torn down and re-laid.
    run.harness
        .device
        .sim
        .settings
        .insert(setting::TBR_END_NOT_INDICATED, 0);
    run.status();
    assert_eq!(run.run(absolute(1_200)), Outcome::Completed(Report::Done));
    // The 0% now has margin over the bolus. A refuse on StartStopTbr is the
    // sentinel: re-laying the TBR would fail with it, so success proves the next
    // command kept the running 0% and only replaced the bolus.
    run.harness.device.refuse = Some((uuids::START_STOP_TBR, 0xB0));
    assert_eq!(run.run(absolute(820)), Outcome::Completed(Report::Done));
    // A suspend likewise keeps the running 0% rather than re-laying it.
    assert_eq!(run.run(absolute(0)), Outcome::Completed(Report::Done));
}

#[cfg(feature = "delivery")]
#[test]
fn a_temp_basal_whose_clear_is_refused_is_reported() {
    let mut run = Run::new(pump(), &Blob::default());
    run.status();
    assert_eq!(run.run(absolute(1_200)), Outcome::Completed(Report::Done));
    // A new temp basal must first clear the running 0% TBR to 100%; that clear
    // write is refused outright, and the failure is surfaced, not dropped.
    run.harness.device.refuse = Some((uuids::START_STOP_TBR, 0xB0));
    assert_eq!(
        run.run(absolute(820)),
        Outcome::Failed(Failure::Status(0xB0))
    );
}

#[cfg(feature = "delivery")]
#[test]
fn a_temp_basal_cancel_reports_a_refused_extended_stop() {
    let mut run = Run::new(pump(), &Blob::default());
    run.status();
    // An absolute temp basal is running, emulated by a 0% TBR plus an extended
    // bolus. Cancelling it must stop that bolus before lifting the 0%; if the stop
    // write fails, the cancel fails outright rather than resuming scheduled basal
    // on top of a bolus still delivering.
    assert_eq!(run.run(absolute(1_200)), Outcome::Completed(Report::Done));
    run.harness.device.refuse = Some((uuids::START_STOP_BOLUS, 0x87));
    assert_eq!(
        run.run(Command::CancelTempBasal),
        Outcome::Failed(Failure::Status(0x87))
    );
}

#[cfg(feature = "delivery")]
#[test]
fn a_zero_rate_temp_basal_reports_a_refused_extended_stop() {
    let mut run = Run::new(pump(), &Blob::default());
    run.status();
    // An emulated temp basal is running (0% TBR plus an extended bolus). A rate-0
    // suspend must stop that bolus first; if the stop write is refused, the suspend
    // fails rather than laying a 0% TBR over a bolus still delivering.
    assert_eq!(run.run(absolute(1_200)), Outcome::Completed(Report::Done));
    run.harness.device.refuse = Some((uuids::START_STOP_BOLUS, 0x87));
    assert_eq!(run.run(absolute(0)), Outcome::Failed(Failure::Status(0x87)));
}

#[cfg(feature = "delivery")]
#[test]
fn a_cleared_temp_basal_whose_replacement_is_unconfirmed_is_unknown() {
    let mut run = Run::new(pump(), &Blob::default());
    run.status();
    // The pump keeps reporting a running non-neutral TBR (50%): a new temp basal
    // clears it first, but the 0% it then sets never reads back, so delivery cannot
    // be confirmed. Having already cleared the old TBR, that is unknown, not a plain
    // failure. (18 bytes, so `System::decode` skips the CRC check.)
    let mut frame = vec![10u8];
    frame.extend(1_000i32.to_le_bytes()); // reservoir
    frame.push(4); // battery
    frame.extend(800i32.to_le_bytes()); // basal rate
    frame.extend(50i32.to_le_bytes()); // percent: a running 50% TBR
    frame.extend(0i32.to_le_bytes()); // remaining
    run.harness.device.answer = Some((uuids::GET_SYSTEM_STATUS, frame));
    assert_eq!(run.run(absolute(1_200)), Outcome::Unknown);
}

#[cfg(feature = "delivery")]
#[test]
fn a_refused_suspend_is_reported() {
    let mut run = Run::new(pump(), &Blob::default());
    run.status();
    // A rate-0 suspend whose 0% TBR write is refused is reported, not swallowed.
    run.harness.device.refuse = Some((uuids::START_STOP_TBR, 0xB0));
    assert_eq!(run.run(absolute(0)), Outcome::Refused(Refusal::Busy));
}

#[cfg(feature = "delivery")]
#[test]
fn a_basal_profile_write_that_fails_partway_is_unknown() {
    let mut run = Run::new(pump(), &Blob::default());
    run.status();
    run.harness.device.refuse = Some((uuids::SETTING_VALUE, 0x82));
    let profile = BasalProfile::new(vec![BasalSegment {
        start: Duration::ZERO,
        rate: BasalRate::from_milliunits_per_hour(900),
    }])
    .unwrap();
    assert_eq!(
        run.run(Command::SetBasalProfile { profile }),
        Outcome::Unknown
    );
}

#[cfg(feature = "delivery")]
#[test]
fn a_dose_refused_while_the_pump_is_quietly_stopped_is_not_running() {
    let mut run = Run::new(sim(), &Blob::default());
    run.status();
    let now = run.harness.now;
    run.harness.device.stop(now);
    assert_eq!(
        run.run(Command::Bolus {
            amount: units(1_000)
        }),
        Outcome::Refused(Refusal::NotRunning)
    );
}

#[test]
fn a_running_temp_basal_without_a_remaining_field_is_unknown() {
    let mut status = vec![10u8];
    status.extend(1_000i32.to_le_bytes());
    status.push(4);
    status.extend(800i32.to_le_bytes());
    status.extend(150i32.to_le_bytes());
    let mut run = Run::new(pump(), &Blob::default());
    run.status();
    run.harness.device.answer = Some((uuids::GET_SYSTEM_STATUS, status));
    assert_eq!(run.status().therapy.basal, Basal::Unknown);
}

// --- Native percentage temp-basal strategy (MODE B) -------------------------

#[cfg(feature = "delivery")]
fn nsim() -> YpsoSim {
    // Strategy B needs the pump's own profile as the percentage reference, and
    // this driver reads it only from the active A bank (selection == 3).
    let mut sim = sim();
    sim.settings.insert(setting::BASAL_PROFILE_SELECTION, 3);
    // Pump does not signal temp-basal end, so a native TBR is padded past its
    // window (the no-padding case is covered by the test that sets this to 1).
    sim.settings.insert(setting::TBR_END_NOT_INDICATED, 0);
    sim
}

#[cfg(feature = "delivery")]
fn temp_rate(status: &PumpStatus) -> TempBasalRate {
    match status.therapy.basal {
        Basal::Temporary { rate, .. } => rate,
        ref other => panic!("not a temporary basal: {other:?}"),
    }
}

#[cfg(feature = "delivery")]
fn abs(milli: u32) -> TempBasalRate {
    TempBasalRate::Absolute(BasalRate::from_milliunits_per_hour(milli))
}

#[cfg(feature = "delivery")]
#[test]
fn an_extended_bolus_status_with_an_insane_amount_is_rejected() {
    // A 44-byte extended bolus-status frame with a valid CRC but an impossibly
    // large amount is undecodable garbage: reject it, do not read a dose off it.
    let mut run = Run::new(pump(), &Blob::default());
    run.status();
    let mut frame = vec![1u8];
    frame.extend([0u8; 41]);
    frame[22..26].copy_from_slice(&1_000_000_000i32.to_le_bytes());
    let crc = crc16(&frame);
    frame.extend(crc.to_le_bytes());
    run.harness.device.answer = Some((uuids::GET_BOLUS_STATUS, frame));
    assert_eq!(run.run(Command::Status), Outcome::Failed(Failure::Protocol));
}

#[cfg(feature = "delivery")]
#[test]
fn a_native_temp_basal_runs_as_a_percentage_and_reports_absolute() {
    // Base 0.80 U/h (slot 80), request 1.20 U/h -> 150%, within the gate: enacted
    // as a native 150% TBR and reported back, both live and in status, in absolute.
    let mut run = Run::native(Pump::new(nsim()), &Blob::default());
    run.status();
    assert_eq!(run.run(absolute(1_200)), Outcome::Completed(Report::Done));
    assert_eq!(temp_rate(&run.status()), abs(1_200));
}

#[cfg(feature = "delivery")]
#[test]
fn a_second_native_temp_basal_clears_the_running_one_first() {
    // The first leaves a running 150%; the second (200%) is not over a 0%, but the
    // reference driver clears any running TBR to 100% before re-programming, so
    // the clear path runs and the new rate is reported in absolute.
    let mut run = Run::native(Pump::new(nsim()), &Blob::default());
    run.status();
    assert_eq!(run.run(absolute(1_200)), Outcome::Completed(Report::Done));
    assert_eq!(run.run(absolute(1_600)), Outcome::Completed(Report::Done));
    assert_eq!(temp_rate(&run.status()), abs(1_600));
}

#[cfg(feature = "delivery")]
#[test]
fn a_native_temp_basal_above_the_long_scale_uses_the_short_regime() {
    // 225% is above the 200% long-regime scale yet within the 250% ceiling and
    // within 5%: enacted natively on the short regime.
    let mut run = Run::native(Pump::new(nsim()), &Blob::default());
    run.status();
    assert_eq!(run.run(absolute(1_800)), Outcome::Completed(Report::Done));
    assert_eq!(temp_rate(&run.status()), abs(1_800));
}

#[cfg(feature = "delivery")]
#[test]
fn a_native_temp_basal_without_the_end_signal_uses_no_padding() {
    // Setting 120 != 0 means the pump signals temp-basal end, so the native TBR
    // is programmed without the end-avoidance padding.
    let mut sim = nsim();
    sim.settings.insert(setting::TBR_END_NOT_INDICATED, 1);
    let mut run = Run::native(Pump::new(sim), &Blob::default());
    run.status();
    assert_eq!(run.run(absolute(1_200)), Outcome::Completed(Report::Done));
    assert_eq!(temp_rate(&run.status()), abs(1_200));
}

#[cfg(feature = "delivery")]
#[test]
fn a_native_temp_basal_over_the_ceiling_falls_back_to_the_emulation() {
    // 300% requested, clamped to the 250% ceiling -> more than 5% short, and an
    // extended bolus is available, so it declines to the emulation: a 0% TBR
    // (reported as absolute 0) plus a running extended bolus.
    let mut run = Run::native(Pump::new(nsim()), &Blob::default());
    run.status();
    assert_eq!(run.run(absolute(2_400)), Outcome::Completed(Report::Done));
    let status = run.status();
    assert_eq!(temp_rate(&status), abs(0));
    assert!(matches!(status.therapy.extended, Extended::Running { .. }));
}

#[cfg(feature = "delivery")]
#[test]
fn a_native_temp_basal_against_an_unread_bank_falls_back() {
    // The active bank is not the A bank this driver reads, so the percentage has
    // no reference: it declines to the emulation.
    let mut sim = nsim();
    sim.settings.insert(setting::BASAL_PROFILE_SELECTION, 5);
    let mut run = Run::native(Pump::new(sim), &Blob::default());
    run.status();
    assert_eq!(run.run(absolute(1_200)), Outcome::Completed(Report::Done));
    assert!(matches!(
        run.status().therapy.extended,
        Extended::Running { .. }
    ));
}

#[cfg(feature = "delivery")]
#[test]
fn a_native_temp_basal_with_no_scheduled_basal_falls_back() {
    // The scheduled basal at this hour is zero, so there is nothing to take a
    // percentage of: it declines to the emulation.
    let mut sim = nsim();
    sim.settings.insert(setting::basal_a(12), 0);
    let mut run = Run::native(Pump::new(sim), &Blob::default());
    run.status();
    assert_eq!(run.run(absolute(1_200)), Outcome::Completed(Report::Done));
    assert!(matches!(
        run.status().therapy.extended,
        Extended::Running { .. }
    ));
}

#[cfg(all(feature = "opn", feature = "delivery"))]
#[test]
fn a_native_temp_basal_without_a_fallback_enacts_the_clamped_percentage() {
    // An OPN pump (pump_base 1.0) has no extended bolus, so no emulation to fall
    // back to: a rate the ceiling clamps is enacted natively regardless. 300%
    // clamps to the 250% ceiling and reports 0.80 * 250% = 2.00 U/h.
    let mut pump = opn();
    pump.versions.pump_base = "1.0".into();
    pump.settings.insert(setting::BASAL_PROFILE_SELECTION, 3);
    let mut run = Run::native(Pump::new(pump), &Blob::opn());
    run.status();
    assert_eq!(run.run(absolute(2_400)), Outcome::Completed(Report::Done));
    assert_eq!(temp_rate(&run.status()), abs(2_000));
}

#[cfg(all(feature = "opn", feature = "delivery"))]
#[test]
fn a_native_rate_that_rounds_below_one_percent_without_a_fallback_is_refused() {
    // An OPN pump (no extended bolus), so no fallback. 0.04 U/h against a 0.80
    // base rounds to 0%, and nothing can stand in: refused, not a silent suspend.
    let mut pump = opn();
    pump.versions.pump_base = "1.0".into();
    pump.settings.insert(setting::BASAL_PROFILE_SELECTION, 3);
    let mut run = Run::native(Pump::new(pump), &Blob::opn());
    assert_eq!(run.run(absolute(4)), Outcome::Refused(Refusal::OutOfLimits));
}

#[cfg(feature = "delivery")]
#[test]
fn a_native_temp_basal_appears_in_history_as_an_absolute_rate() {
    // History logs a TBR as a percentage; under the native strategy the driver
    // resolves it to the delivered absolute rate against the pump's own profile.
    let mut run = Run::native(Pump::new(nsim()), &Blob::default());
    run.status();
    assert!(matches!(
        run.run(Command::Bolus { amount: units(500) }),
        Outcome::Completed(_)
    ));
    assert_eq!(run.run(absolute(1_200)), Outcome::Completed(Report::Done));
    let entries = run.history(0);
    let rates: Vec<_> = entries
        .iter()
        .filter_map(|e| match &e.event {
            pump_shared::HistoryEvent::TempBasal { rate, .. } => Some(*rate),
            _ => None,
        })
        .collect();
    assert!(rates.contains(&abs(1_200)), "{rates:?}");
}

#[cfg(feature = "delivery")]
#[test]
fn an_emulated_tbr_under_the_native_strategy_stays_a_percentage_in_history() {
    // With an unreadable bank the native strategy emulates; its 0% TBR has no
    // profile to resolve against, so it stays a percentage in history.
    let mut sim = nsim();
    sim.settings.insert(setting::BASAL_PROFILE_SELECTION, 5);
    let mut run = Run::native(Pump::new(sim), &Blob::default());
    run.status();
    assert_eq!(run.run(absolute(1_200)), Outcome::Completed(Report::Done));
    let entries = run.history(0);
    assert!(
        entries.iter().any(|e| matches!(
            &e.event,
            pump_shared::HistoryEvent::TempBasal {
                rate: TempBasalRate::Percent(_),
                ..
            }
        )),
        "{entries:?}"
    );
}

#[cfg(feature = "delivery")]
#[test]
fn a_native_temp_basal_whose_write_is_refused_is_surfaced() {
    // The profile reads succeed and the percentage is within the gate, but the
    // pump refuses the TBR write; the refusal is surfaced, not swallowed.
    let mut run = Run::native(Pump::new(nsim()), &Blob::default());
    run.status();
    run.harness.device.refuse = Some((uuids::START_STOP_TBR, 0xB0));
    assert_eq!(run.run(absolute(1_200)), Outcome::Refused(Refusal::Busy));
}

#[cfg(feature = "delivery")]
#[test]
fn a_native_temp_basal_surfaces_a_failure_reading_its_reference() {
    // A read failing anywhere in the native path (the profile reference or the
    // TBR write) is surfaced, not hung or silently dropped.
    for gap in 0..24 {
        let mut run = Run::native(Pump::new(nsim()), &Blob::default());
        run.status();
        let first = run.harness.transcript.len() + 1;
        run.harness.faults.insert(first + gap, Fault::BleTimeout);
        let id = run.submit(absolute(1_200));
        assert!(run.outcome(id).is_some());
    }
}

#[cfg(feature = "delivery")]
#[test]
fn a_native_status_surfaces_a_failure_reading_the_reference() {
    // Resolving a running native TBR to absolute reads the profile reference; a
    // failure there is surfaced on the status command.
    for gap in 0..22 {
        let mut run = Run::native(Pump::new(nsim()), &Blob::default());
        run.status();
        assert_eq!(run.run(absolute(1_200)), Outcome::Completed(Report::Done));
        let first = run.harness.transcript.len() + 1;
        run.harness.faults.insert(first + gap, Fault::BleTimeout);
        let id = run.submit(Command::Status);
        assert!(run.outcome(id).is_some());
    }
}

#[cfg(feature = "delivery")]
#[test]
fn a_native_history_surfaces_a_failure_reading_the_profile() {
    // History resolution reads the profile; a failure there is surfaced on the
    // read-history command.
    for gap in 0..40 {
        let mut run = Run::native(Pump::new(nsim()), &Blob::default());
        run.status();
        let first = run.harness.transcript.len() + 1;
        run.harness.faults.insert(first + gap, Fault::BleTimeout);
        let id = run.submit(read_all());
        assert!(run.outcome(id).is_some());
    }
}

#[test]
fn a_system_status_with_a_bad_crc_is_a_protocol_error() {
    let mut status = vec![10u8];
    status.extend(1_000i32.to_le_bytes());
    status.push(4);
    status.extend(800i32.to_le_bytes());
    status.extend(100i32.to_le_bytes());
    status.extend(0i32.to_le_bytes());
    status.extend([0xFF, 0xFF]);
    let mut run = Run::new(pump(), &Blob::default());
    run.status();
    run.harness.device.answer = Some((uuids::GET_SYSTEM_STATUS, status));
    assert_eq!(run.run(Command::Status), Outcome::Failed(Failure::Protocol));
}

#[cfg(feature = "diag")]
#[test]
fn a_diag_build_decodes_and_logs_the_bolus_notification() {
    fn logs(run: &mut Run<YpsoSim>) -> Vec<String> {
        let mut lines = Vec::new();
        while let Some(event) = run.engine.poll_event() {
            if let Event::Log { line, .. } = event {
                lines.push(line);
            }
        }
        lines
    }
    let notify = |data: Vec<u8>, characteristic| Notification {
        service: uuids::CONTROL_SERVICE,
        characteristic,
        data,
    };

    // Before a link exists there is no session to decode against: the
    // notification is dropped without panicking and emits nothing.
    let mut fresh = engine();
    fresh.handle_notification(notify(vec![0; 5], uuids::CONTROL_NOTIFY));
    assert!(fresh.poll_event().is_none());

    let mut run = Run::new(sim(), &Blob::default());
    logs(&mut run); // drain the connect/status logs.

    // A sealed 10-byte frame: fast_status(0), fast_seq(1-4), slow_status(5), slow_seq(6-9).
    let mut payload = vec![1u8];
    payload.extend(7u32.to_le_bytes());
    payload.push(2);
    payload.extend(9u32.to_le_bytes());
    let sealed = Crypto::new(KEY)
        .seal(&payload, 0, 1, &[0u8; NONCE_LEN])
        .unwrap();
    run.engine
        .handle_notification(notify(sealed, uuids::CONTROL_NOTIFY));
    let logged = logs(&mut run);
    assert_eq!(logged.len(), 1);
    assert!(
        logged[0].starts_with("ypso notify fast=1/7 slow=2/9 len=62 bytes="),
        "{}",
        logged[0]
    );

    // A frame on another characteristic is ignored; an undecodable one logs raw.
    run.engine
        .handle_notification(notify(vec![0; 5], uuids::GET_SYSTEM_STATUS));
    run.engine
        .handle_notification(notify(vec![0; 5], uuids::CONTROL_NOTIFY));
    let logged = logs(&mut run);
    assert_eq!(logged, ["ypso notify undecoded len=5 bytes=0000000000"]);

    // A frame that decrypts cleanly but is too short to carry the ten fields is
    // logged raw too, not decoded from out-of-range bytes.
    let short = Crypto::new(KEY)
        .seal(&[0u8; 5], 0, 2, &[0u8; NONCE_LEN])
        .unwrap();
    run.engine
        .handle_notification(notify(short, uuids::CONTROL_NOTIFY));
    let logged = logs(&mut run);
    assert_eq!(logged.len(), 1);
    assert!(
        logged[0].starts_with("ypso notify undecoded len=57 bytes="),
        "{}",
        logged[0]
    );
}
