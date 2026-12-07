use super::*;

/// Decides which datagrams a simulated link drops.
type Drop = Box<dyn FnMut(&Seen) -> bool>;

/// What a test can see of a computer → phone datagram.
#[derive(Debug, Clone, Copy)]
struct Seen {
    frame: Option<u64>,
    index: u16,
    resend: bool,
    /// Random number in 0..1 for loss rates.
    roll: f64,
}

/// A computer and a phone joined by a link with fixed latency and
/// test-controlled loss, stepped one millisecond at a time.
struct Link {
    keys: Keys,
    start: Instant,
    now: Instant,
    sender: Sender,
    assembler: Assembler,
    spy: Cipher,
    to_phone: VecDeque<(Instant, Vec<u8>)>,
    to_computer: VecDeque<(Instant, Vec<u8>)>,
    latency: Duration,
    drop_down: Drop,
    up_loss: f64,
    rng: u64,
    delivered: Vec<Delivered>,
}

impl Link {
    fn new() -> Self {
        let keys = Keys::generate();
        let start = Instant::now();
        let sender = Sender::new(&keys, RateControl::new(1_000, 20_000), start);
        let assembler = Assembler::new(&keys, 4 * 1024 * 1024);
        let mut link = Self {
            spy: Cipher::new(&keys, true),
            keys,
            start,
            now: start,
            sender,
            assembler,
            to_phone: VecDeque::new(),
            to_computer: VecDeque::new(),
            latency: Duration::from_millis(3),
            drop_down: Box::new(|_| false),
            up_loss: 0.0,
            rng: 0x9e37_79b9_7f4a_7c15,
            delivered: Vec::new(),
        };
        // The probe exchange confirms the path.
        while !link.sender.confirmed() {
            link.step();
        }
        link
    }

    fn roll(&mut self) -> f64 {
        // xorshift64
        self.rng ^= self.rng << 13;
        self.rng ^= self.rng >> 7;
        self.rng ^= self.rng << 17;
        (self.rng >> 11) as f64 / (1u64 << 53) as f64
    }

    fn seen(&mut self, datagram: &[u8]) -> Seen {
        let roll = self.roll();
        let opened = self.spy.open(datagram).unwrap();
        if opened.kind != KIND_FRAGMENT {
            return Seen {
                frame: None,
                index: 0,
                resend: false,
                roll,
            };
        }
        let body = &opened.body;
        Seen {
            frame: Some(u64::from_be_bytes(body[..8].try_into().unwrap())),
            index: u16::from_be_bytes([body[12], body[13]]),
            resend: opened.flags & FLAG_RETRANSMIT != 0,
            roll,
        }
    }

    fn step(&mut self) {
        self.now += Duration::from_millis(1);
        let now = self.now;
        while let Some(datagram) = self.sender.poll_transmit(now) {
            let seen = self.seen(&datagram);
            if !(self.drop_down)(&seen) {
                self.to_phone.push_back((now + self.latency, datagram));
            }
        }
        while self.to_phone.front().is_some_and(|(at, _)| *at <= now) {
            let (_, datagram) = self.to_phone.pop_front().unwrap();
            self.assembler.receive(&datagram, now).unwrap();
        }
        while let Some(output) = self.assembler.poll(now) {
            match output {
                Output::Frame(frame) => self.delivered.push(frame),
                Output::Transmit(report) => {
                    if self.roll() >= self.up_loss {
                        self.to_computer.push_back((now + self.latency, report));
                    }
                }
            }
        }
        while self.to_computer.front().is_some_and(|(at, _)| *at <= now) {
            let (_, report) = self.to_computer.pop_front().unwrap();
            self.sender.receive(&report, now).unwrap();
        }
    }

    fn run_for(&mut self, duration: Duration) {
        let until = self.now + duration;
        while self.now < until {
            self.step();
        }
    }

    fn elapsed(&self) -> Duration {
        self.now - self.start
    }

    fn ids(&self) -> Vec<u64> {
        self.delivered.iter().map(|d| d.id).collect()
    }
}

fn payload(id: u64, len: usize) -> Vec<u8> {
    (0..len).map(|i| (i as u64 * 31 + id) as u8).collect()
}

#[test]
fn delivers_frames_in_order_on_a_clean_link() {
    let mut link = Link::new();
    let sizes = [0, 1, FRAGMENT_DATA, FRAGMENT_DATA + 1, 300_000, 900, 4_000];
    for (n, &len) in sizes.iter().enumerate() {
        let id = n as u64 + 1;
        link.sender
            .send_frame(id, id == 1, payload(id, len))
            .unwrap();
        link.run_for(Duration::from_millis(20));
    }
    link.run_for(Duration::from_millis(100));
    assert_eq!(link.ids(), (1..=sizes.len() as u64).collect::<Vec<_>>());
    for (n, frame) in link.delivered.iter().enumerate() {
        assert_eq!(frame.payload, payload(frame.id, sizes[n]));
        assert_eq!(frame.keyframe, frame.id == 1);
    }
    assert_eq!(link.sender.stats().resent, 0);
    assert_eq!(link.assembler.stats().skipped, 0);
    assert!(link.sender.stats().rtt.unwrap() >= Duration::from_millis(5));
}

#[test]
fn recovers_from_steady_loss_both_ways() {
    let mut link = Link::new();
    link.drop_down = Box::new(|seen| seen.roll < 0.1);
    link.up_loss = 0.1;
    for id in 1..=100 {
        // One keyframe, so no frame may be skipped for a later one.
        let len = match id {
            1 => 200_000,
            _ if id % 10 == 0 => 80_000,
            _ => 12_000,
        };
        link.sender
            .send_frame(id, id == 1, payload(id, len))
            .unwrap();
        link.run_for(Duration::from_millis(16));
    }
    link.run_for(Duration::from_millis(300));
    assert_eq!(link.ids(), (1..=100).collect::<Vec<_>>());
    assert!(
        link.delivered
            .iter()
            .all(|d| d.payload == payload(d.id, d.payload.len()))
    );
    assert!(link.sender.stats().resent > 0);
    assert_eq!(link.assembler.stats().skipped, 0);
    // A tenth lost is congestion: the bitrate came down.
    assert!(link.sender.rate().target_kbps() < 20_000);
}

#[test]
fn asks_again_for_a_frame_that_vanished() {
    let mut link = Link::new();
    link.drop_down = Box::new(|seen| seen.frame == Some(2) && !seen.resend);
    for id in 1..=3 {
        link.sender
            .send_frame(id, id == 1, payload(id, 5_000))
            .unwrap();
        link.run_for(Duration::from_millis(5));
    }
    link.run_for(Duration::from_millis(100));
    assert_eq!(link.ids(), vec![1, 2, 3]);
    assert_eq!(link.assembler.stats().skipped, 0);
}

#[test]
fn finds_a_lost_tail_with_nothing_after_it() {
    let mut link = Link::new();
    // All of the only frame is lost the first time: the phone can't know it
    // exists until the computer probes with its last fragment.
    link.drop_down = Box::new(|seen| seen.frame == Some(1) && !seen.resend);
    let probes = link.sender.stats().probes;
    link.sender.send_frame(1, true, payload(1, 50_000)).unwrap();
    link.run_for(Duration::from_millis(150));
    assert_eq!(link.ids(), vec![1]);
    assert!(link.sender.stats().probes > probes);
}

#[test]
fn skips_a_frame_that_never_completes() {
    let mut link = Link::new();
    link.drop_down = Box::new(|seen| seen.frame == Some(2) && seen.index == 1);
    for id in 1..=4 {
        link.sender
            .send_frame(id, id == 1, payload(id, 5_000))
            .unwrap();
        link.run_for(Duration::from_millis(16));
    }
    link.run_for(FRAME_DEADLINE + Duration::from_millis(50));
    assert_eq!(link.ids(), vec![1, 3, 4]);
    assert_eq!(link.assembler.stats().skipped, 1);
}

#[test]
fn a_keyframe_overrides_what_is_missing() {
    let mut link = Link::new();
    link.drop_down = Box::new(|seen| seen.frame == Some(2));
    for id in 1..=3 {
        link.sender
            .send_frame(id, id != 2, payload(id, 5_000))
            .unwrap();
        link.run_for(Duration::from_millis(5));
    }
    link.run_for(Duration::from_millis(20));
    // Well before the deadline: frame 2 can't matter after keyframe 3.
    assert!(link.elapsed() < FRAME_DEADLINE);
    assert_eq!(link.ids(), vec![1, 3]);
}

#[test]
fn paces_a_large_frame() {
    let mut link = Link::new();
    link.sender
        .send_frame(1, true, payload(1, 1_000_000))
        .unwrap();
    link.run_for(Duration::from_millis(10));
    // 160 Mbit/s (eight times the bitrate) for 10 ms plus the burst
    // allowance, not the whole frame at once.
    let sent = link.sender.stats().bytes;
    assert!(sent < 260_000, "{sent} bytes in 10 ms");
    assert!(sent > 150_000, "{sent} bytes in 10 ms");
    link.run_for(Duration::from_millis(200));
    assert_eq!(link.ids(), vec![1]);
}

#[test]
fn rejects_tampered_foreign_and_reflected_datagrams() {
    let keys = Keys::generate();
    let now = Instant::now();
    let mut sender = Sender::new(&keys, RateControl::new(1_000, 20_000), now);
    let mut assembler = Assembler::new(&keys, 1 << 20);
    let probe = sender.poll_transmit(now).unwrap();

    let mut tampered = probe.clone();
    *tampered.last_mut().unwrap() ^= 1;
    assert_eq!(
        assembler.receive(&tampered, now),
        Err(Error::Authentication)
    );

    let mut other = Assembler::new(&Keys::generate(), 1 << 20);
    assert_eq!(other.receive(&probe, now), Err(Error::WrongSession));

    assert_eq!(assembler.receive(&probe[..20], now), Err(Error::Truncated));
    assert_eq!(
        assembler.receive(&vec![0; MAX_DATAGRAM + 1], now),
        Err(Error::Oversized)
    );

    // The phone's own report doesn't open as if it came from the computer.
    assembler.receive(&probe, now).unwrap();
    let Some(Output::Transmit(report)) = assembler.poll(now) else {
        panic!("no report")
    };
    let mut phone = Assembler::new(&keys, 1 << 20);
    assert_eq!(phone.receive(&report, now), Err(Error::Invalid));
    // A probe isn't a report.
    assert_eq!(sender.receive(&probe, now), Err(Error::Invalid));
    sender.receive(&report, now).unwrap();
    assert!(sender.confirmed());
    assert_eq!(assembler.stats().rejected, 3);
}

#[test]
fn rejects_frames_over_the_limit() {
    let keys = Keys::generate();
    let now = Instant::now();
    let mut sender = Sender::new(&keys, RateControl::new(1_000, 20_000), now);
    let mut assembler = Assembler::new(&keys, 1_000);
    sender.heard = Some(now);
    sender.send_frame(1, true, vec![0; 2_000]).unwrap();
    let datagram = sender.poll_transmit(now).unwrap();
    assert_eq!(assembler.receive(&datagram, now), Err(Error::FrameTooLarge));
}

#[test]
fn rate_control_backs_off_and_recovers() {
    let start = Instant::now();
    let mut rate = RateControl::new(2_000, 20_000);
    assert_eq!(rate.target_kbps(), 20_000);
    let mut now = start;
    // Loss halves it within a second or so, but never below the floor.
    for _ in 0..10 {
        now += Duration::from_millis(100);
        rate.update(0.2, Duration::ZERO, now);
    }
    let low = rate.target_kbps();
    assert!(low < 10_000, "{low}");
    for _ in 0..100 {
        now += Duration::from_millis(100);
        rate.update(0.2, Duration::ZERO, now);
    }
    assert_eq!(rate.target_kbps(), 2_000);
    // A queue building counts too.
    let mut queued = RateControl::new(2_000, 20_000);
    queued.update(0.0, Duration::from_millis(80), start);
    assert_eq!(queued.target_kbps(), 16_000);
    // Clean for six seconds: back to the top from the floor.
    for _ in 0..60 {
        now += Duration::from_millis(100);
        rate.update(0.0, Duration::from_millis(5), now);
    }
    assert_eq!(rate.target_kbps(), 20_000);
    rate.set_limits(1_000, 5_000);
    assert_eq!(rate.target_kbps(), 5_000);
}

#[test]
fn keys_stay_out_of_debug_output() {
    let keys = Keys::generate();
    assert_eq!(format!("{keys:?}"), "Keys { .. }");
    let _ = &Link::new().keys;
}

/// The receiver only sends a new frame while fewer than three are waiting
/// for the phone to show them, so the stream must recover on its own timers
/// with nothing new arriving. A gap makes the phone ask for a keyframe,
/// which also clears the window (as `RemoteVideo` and `run_video` do).
#[test]
fn recovers_from_loss_while_the_window_is_full() {
    let mut link = Link::new();
    link.drop_down = Box::new(|seen| seen.roll < 0.05);
    link.up_loss = 0.05;
    let mut next = 1_u64;
    let mut in_flight: VecDeque<u64> = VecDeque::new();
    let mut shown = 0_u64;
    let mut seen_delivered = 0;
    let mut want_keyframe = true;
    let mut last_progress = link.now;
    let mut longest = Duration::ZERO;
    let mut keyframes = 0;
    let mut tick = 0_u64;
    while link.elapsed() < Duration::from_secs(30) {
        if tick.is_multiple_of(16) && in_flight.len() < 3 {
            let keyframe = std::mem::take(&mut want_keyframe);
            keyframes += u32::from(keyframe);
            let len = if keyframe { 250_000 } else { 4_000 };
            link.sender.send_frame(next, keyframe, payload(next, len)).unwrap();
            in_flight.push_back(next);
            next += 1;
        }
        tick += 1;
        link.step();
        for frame in &link.delivered[seen_delivered..] {
            if frame.id != shown + 1 && !frame.keyframe {
                // A gap: the decoder resets and asks for a keyframe.
                in_flight.clear();
                want_keyframe = true;
            } else {
                in_flight.retain(|id| *id > frame.id);
                last_progress = link.now;
            }
            shown = frame.id;
        }
        seen_delivered = link.delivered.len();
        longest = longest.max(link.now - last_progress);
    }
    assert!(
        longest < Duration::from_secs(1),
        "stalled for {longest:?} (shown {shown} of {next}, {keyframes} keyframes)"
    );
    assert!(keyframes < 60, "{keyframes} keyframes in 30 s");
}
