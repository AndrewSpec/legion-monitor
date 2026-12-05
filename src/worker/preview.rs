//! One worker-owned transaction at a time. Only the decision channel is
//! serviced during the countdown; no hardware/compositor probe can delay it.
use super::*;
use std::sync::mpsc::RecvTimeoutError;

const WINDOW: Duration = Duration::from_secs(15);
const MODES: [u8; 8] = [0x60, 0xf0, 0xf4, 0xf5, 0x95, 0x96, 0x97, 0x98];
const INDEXES: [u16; 3] = [
    catalog::DP_VERSION_FEATURE,
    catalog::USB_SPEED_FEATURE,
    catalog::TRUE_SPLIT_FEATURE,
];

type Rect = (u16, u16, u16, u16);

pub(super) struct Baseline {
    monitor: Monitor,
    values: BTreeMap<u8, VcpValue>,
    indexed: BTreeMap<u16, u16>,
    desktop: Option<topology::DesktopBaseline>,
}

impl Baseline {
    pub(super) fn new(
        monitor: Monitor,
        values: BTreeMap<u8, VcpValue>,
        indexed: BTreeMap<u16, u16>,
        desktop: Option<topology::DesktopBaseline>,
    ) -> Self {
        Self {
            monitor,
            values,
            indexed,
            desktop,
        }
    }

    fn picture(&self) -> Option<Picture> {
        let split = self.indexed.get(&catalog::TRUE_SPLIT_FEATURE).copied();
        if self.monitor.is_r45w_30() && split.is_none() {
            return None;
        }
        if let Some(value) = split.filter(|v| *v != 0) {
            return Some(Picture::TrueSplit(value, source_of(&self.values)?));
        }
        match catalog::multi_mode(value(&self.values, 0xf4)) {
            MultiMode::Off => Some(Picture::Single(source_of(&self.values)?)),
            MultiMode::PictureByPicture => {
                let (left, right) = pair_of(&self.values)?;
                let layout = value(&self.values, 0xf5)?;
                catalog::split_layout_for(layout)?;
                Some(Picture::Pbp(left, right, layout))
            }
            MultiMode::PictureInPicture => {
                let (main, inset) = pair_of(&self.values)?;
                let rect = rectangle(&self.values)?;
                (rect.0 < rect.2 && rect.1 < rect.3).then_some(Picture::Pip(main, inset, rect))
            }
            MultiMode::Unknown => None,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Picture {
    Single(u16),
    Pbp(u16, u16, u16),
    Pip(u16, u16, Rect),
    TrueSplit(u16, u16),
}

fn value(values: &BTreeMap<u8, VcpValue>, code: u8) -> Option<u16> {
    values.get(&code).map(|v| v.value)
}

fn source_of(values: &BTreeMap<u8, VcpValue>) -> Option<u16> {
    value(values, 0x60)
        .map(|v| v & 0xff)
        .filter(|v| catalog::known_source(*v as u8))
}

fn pair_of(values: &BTreeMap<u8, VcpValue>) -> Option<(u16, u16)> {
    catalog::window_sources(value(values, 0x60))
        .or_else(|| catalog::window_sources(value(values, 0xf0)))
}

fn rectangle(values: &BTreeMap<u8, VcpValue>) -> Option<Rect> {
    Some((
        value(values, 0x95)?,
        value(values, 0x96)?,
        value(values, 0x97)?,
        value(values, 0x98)?,
    ))
}

fn select(m: &Monitor, index: u16, events: &Sender<Ev>) -> Result<(), String> {
    write_log(events, catalog::FEATURE_INDEX, index);
    ddc::set(m.display, catalog::FEATURE_INDEX, index)?;
    thread::sleep(FEATURE_INDEX_SETTLE);
    Ok(())
}

pub(super) fn set_other_feature(
    monitor: Option<&Monitor>,
    index: u16,
    value: u16,
    events: &Sender<Ev>,
) {
    let Some(m) = monitor else {
        notice(events, Key::ErrNotConnected, true);
        return;
    };
    if ddc::locked(m.display, 0xf700 | index) {
        notice(events, Key::ErrLocked, true);
        return;
    }
    let requested = [(catalog::FEATURE_VALUE, value)];
    if let Err(error) = select(m, index, events) {
        log(events, error);
        notice(events, Key::WriteFailed, true);
        let _ = events.send(Ev::Feature { index, value: None });
        return;
    }
    write_log(events, catalog::FEATURE_VALUE, value);
    let result = ddc::set(m.display, catalog::FEATURE_VALUE, value);
    thread::sleep(Duration::from_millis(500));
    let values = ddc::read(m.display, &[catalog::FEATURE_VALUE]);
    let (key, argument, error) = write_feedback(&requested, &values, result.err());
    let _ = events.send(Ev::Notice(key, argument, error));
    let _ = events.send(Ev::Feature {
        index,
        value: self::value(&values, catalog::FEATURE_VALUE),
    });
}

fn indexed(m: &Monitor, index: u16, events: &Sender<Ev>) -> Result<u16, String> {
    select(m, index, events)?;
    value(
        &ddc::read(m.display, &[catalog::FEATURE_VALUE]),
        catalog::FEATURE_VALUE,
    )
    .filter(|v| valid_indexed(index, *v))
    .ok_or_else(|| format!("No valid F7 readback for index {index:#04x}"))
}

fn valid_indexed(index: u16, value: u16) -> bool {
    if index == catalog::TRUE_SPLIT_FEATURE {
        catalog::TRUE_SPLIT_MODES.iter().any(|(v, _)| *v == value)
    } else {
        port_feature_value_is_valid(index, value)
    }
}

pub(super) fn read_indexed(
    m: &Monitor,
    caps: &Capabilities,
    events: &Sender<Ev>,
) -> BTreeMap<u16, u16> {
    let mut values = BTreeMap::new();
    for index in INDEXES {
        let got = if m.is_r45w_30() && caps.has_indexed_features() {
            match indexed(m, index, events) {
                Ok(v) => {
                    values.insert(index, v);
                    Some(v)
                }
                Err(e) => {
                    log(events, e);
                    None
                }
            }
        } else {
            None
        };
        let _ = events.send(Ev::Feature { index, value: got });
    }
    values
}

fn log(events: &Sender<Ev>, message: String) {
    let _ = events.send(Ev::Log(LogLine::Text(message)));
}

fn notice(events: &Sender<Ev>, key: Key, error: bool) {
    let _ = events.send(Ev::Notice(key, String::new(), error));
}

fn reconnect(startup: &Monitor) -> Result<Monitor, String> {
    let mut result = ddc::detect_same(startup);
    for _ in 0..2 {
        if result.is_ok() {
            break;
        }
        thread::sleep(Duration::from_secs(1));
        result = ddc::detect_same(startup);
    }
    result
}

struct Device<'a> {
    monitor: Monitor,
    startup: &'a Monitor,
    events: &'a Sender<Ev>,
}

impl Device<'_> {
    fn reconnect(&mut self) -> Result<(), String> {
        self.monitor = reconnect(self.startup)?;
        Ok(())
    }

    fn write(&self, code: u8, value: u16) -> Result<(), String> {
        write_log(self.events, code, value);
        ddc::set(self.monitor.display, code, value)
    }

    // Link-changing writes can report EIO even when applied. The caller
    // reconnects and verifies instead of assuming they landed.
    fn link_write(&self, code: u8, value: u16) -> Result<(), String> {
        match self.write(code, value) {
            Err(e) if ddc::is_transient(&e) => {
                log(self.events, e);
                Ok(())
            }
            result => result,
        }
    }

    fn set_indexed(&mut self, index: u16, value: u16) -> Result<(), String> {
        select(&self.monitor, index, self.events)?;
        self.link_write(catalog::FEATURE_VALUE, value)
    }

    fn wait_link(&mut self, delay: Duration) -> Result<(), String> {
        thread::sleep(delay);
        self.reconnect()
    }

    fn single(&mut self, source: u16, split: u16) -> Result<(), String> {
        if split != 0 {
            self.set_indexed(catalog::TRUE_SPLIT_FEATURE, 0)?;
            self.wait_link(Duration::from_secs(3))?;
        }
        // Skip the selector pair from the shared single plan: when necessary
        // it was already sent, and no F7 write may follow a failed F8 write.
        for (code, v) in single_plan(Some(source), false).into_iter().skip(2) {
            // Clearing PBP can temporarily remove the DDC target between
            // writes. Only replay a step that was not sent, on the same monitor.
            match self.link_write(code, v) {
                Err(error) if ddc::is_no_ddc_display(&error) => {
                    log(self.events, error);
                    self.reconnect()?;
                    self.link_write(code, v)?;
                }
                result => result?,
            }
            thread::sleep(Duration::from_millis(if code == 0xa5 { 400 } else { 120 }));
        }
        // A re-detected display can still return stale mode/input values while
        // the scaler settles. Retry the readback, not the mode-changing writes.
        let deadline = Instant::now() + Duration::from_secs(8);
        thread::sleep(Duration::from_millis(1600));
        loop {
            let error = match ddc::detect_same(self.startup) {
                Ok(monitor) => {
                    self.monitor = monitor;
                    let observed = ddc::read(self.monitor.display, &[0x60, 0xf4]);
                    if !single_feedback(Some(source), &observed, None).2 {
                        return Ok(());
                    }
                    format!(
                        "Monitor did not confirm single-picture mode on input {source:#04x} (F4={:?}, input={:?})",
                        value(&observed, 0xf4),
                        source_of(&observed)
                    )
                }
                Err(error) => error,
            };
            let pause = Duration::from_secs(1);
            if deadline.saturating_duration_since(Instant::now()) <= pause {
                return Err(error);
            }
            thread::sleep(pause);
        }
    }

    fn at_60(&mut self) -> Result<(), String> {
        if topology::scan(&self.monitor.connector)
            .refresh_too_high_for_pip()
            .is_some()
        {
            topology::set_refresh_60(&self.monitor.connector)?;
            self.wait_link(Duration::from_millis(2500))?;
        }
        Ok(())
    }

    fn pbp(&mut self, left: u16, right: u16, layout: Option<u16>) -> Result<(), String> {
        self.at_60()?;
        for (code, v) in split_plan(left, right, layout, true) {
            self.link_write(code, v)?;
            if code != 0x60 {
                self.wait_link(Duration::from_millis(1600))?;
            }
        }
        thread::sleep(Duration::from_millis(1600));
        Ok(())
    }

    fn pip(&mut self, main: u16, inset: u16, rect: Rect) -> Result<(), String> {
        self.at_60()?;
        // Do not hide a monitor that rejects the unmask command. Once hidden,
        // attempt to unmask even on geometry-write failure.
        let mask = self.write(0xa4, 0xffff).is_ok();
        if mask {
            let _ = self.write(0xa4, 0);
            thread::sleep(Duration::from_millis(120));
        }
        let result = pip_rect_plan(rect).into_iter().try_for_each(|(code, v)| {
            self.write(code, v)?;
            thread::sleep(Duration::from_millis(120));
            Ok::<_, String>(())
        });
        if mask {
            let mut shown = self.write(0xa4, 0xffff);
            for _ in 0..4 {
                if shown.is_ok() {
                    break;
                }
                thread::sleep(Duration::from_millis(250));
                shown = self.write(0xa4, 0xffff);
            }
            shown?;
        }
        result?;
        self.link_write(0xa5, 0x0100)?;
        thread::sleep(Duration::from_millis(400));
        self.link_write(0x60, catalog::window_pair(main, inset))?;
        thread::sleep(Duration::from_secs(5));
        Ok(())
    }

    fn true_split(&mut self, split: u16) -> Result<(), String> {
        self.set_indexed(catalog::TRUE_SPLIT_FEATURE, split)?;
        thread::sleep(Duration::from_secs(if split == 0 { 3 } else { 6 }));
        if split != 0 {
            // True Split requires activation before changing the new outputs.
            let mut result = topology::set_refresh_60_all();
            for _ in 0..2 {
                if result.is_ok() {
                    break;
                }
                thread::sleep(Duration::from_millis(1500));
                result = topology::set_refresh_60_all();
            }
            result?;
        }
        Ok(())
    }
}

#[derive(Clone, Copy)]
enum Restore {
    Link { index: u16, value: u16 },
    Picture(Picture),
}

#[derive(Clone, Copy)]
enum Change {
    Link(u16, u16),
    Single(u16),
    Pbp(u16, u16, Option<u16>),
    Layout(u16),
    Pip(u16, u16, Rect, bool),
    TrueSplit(u16),
}

impl Change {
    fn parse(cmd: Cmd) -> Option<Self> {
        let source = |v: u16| (v <= 0xff && catalog::known_source(v as u8)).then_some(v);
        match cmd {
            Cmd::SetFeature {
                index: catalog::TRUE_SPLIT_FEATURE,
                value,
            } if valid_indexed(catalog::TRUE_SPLIT_FEATURE, value) => Some(Self::TrueSplit(value)),
            Cmd::SetFeature { index, value } if valid_indexed(index, value) => {
                Some(Self::Link(index, value))
            }
            Cmd::DisableMultiView {
                source: Some(v), ..
            } => Some(Self::Single(source(v)?)),
            Cmd::SetPbp {
                layout,
                source: Some(v),
            } => Some(Self::Pbp(source(v)?, v, layout)),
            Cmd::ApplySplit {
                left,
                right,
                layout,
                ..
            } => Some(Self::Pbp(source(left)?, source(right)?, layout)),
            Cmd::SetPbpLayout(value) if catalog::split_layout_for(value).is_some() => {
                Some(Self::Layout(value))
            }
            Cmd::ApplyPip {
                corner,
                main: Some(main),
                source: Some(inset),
                leave_pbp,
            } => Some(Self::Pip(source(main)?, source(inset)?, corner, leave_pbp)),
            _ => None,
        }
    }

    fn lock(self, m: &Monitor) -> bool {
        match self {
            Self::Link(index, _) => ddc::locked_with_reply(m.display, 0xf700 | index, 0xf701),
            Self::TrueSplit(_) => ddc::locked(m.display, 0xf700 | catalog::TRUE_SPLIT_FEATURE),
            Self::Pip(..) => ddc::locked(m.display, 0xa500),
            _ => false,
        }
    }

    fn apply(
        self,
        dev: &mut Device<'_>,
        mode: MultiMode,
        source: Option<u16>,
        split: u16,
    ) -> Result<(), String> {
        match self {
            Self::Link(index, value) => {
                dev.set_indexed(index, value)?;
                thread::sleep(Duration::from_millis(500));
            }
            Self::Single(source) => dev.single(source, split)?,
            Self::Pbp(left, right, layout) => {
                if split != 0 || mode == MultiMode::PictureInPicture {
                    dev.single(left, split)?;
                }
                dev.pbp(left, right, layout)?;
            }
            Self::Layout(layout) => {
                dev.link_write(0xf5, layout)?;
                thread::sleep(Duration::from_millis(1600));
            }
            Self::Pip(main, inset, rect, leave_pbp) => {
                if split != 0 || leave_pbp || mode == MultiMode::PictureByPicture {
                    dev.single(main, split)?;
                }
                dev.pip(main, inset, rect)?;
            }
            Self::TrueSplit(value) => {
                if value != 0 && split == 0 && mode != MultiMode::Off {
                    dev.single(source.ok_or("Current input is unknown")?, 0)?;
                }
                dev.true_split(value)?;
            }
        }
        Ok(())
    }
}

fn wait_for_keep(commands: &Receiver<Cmd>, id: u64, deadline: Instant) -> bool {
    while let Some(left) = deadline.checked_duration_since(Instant::now()) {
        match commands.recv_timeout(left) {
            Ok(Cmd::PreviewDecision { id: got, keep }) if got == id => {
                return keep && Instant::now() < deadline
            }
            Ok(Cmd::CancelPreview)
            | Err(RecvTimeoutError::Disconnected | RecvTimeoutError::Timeout) => return false,
            Ok(_) => {} // Stale decision or incompatible command: never run during preview.
        }
    }
    false
}

fn restore(dev: &mut Device<'_>, target: Restore) -> Result<(), String> {
    dev.reconnect()?;
    match target {
        Restore::Link { index, value } => {
            dev.set_indexed(index, value)?;
            dev.wait_link(Duration::from_millis(1600))?;
        }
        Restore::Picture(picture) => {
            let source = match picture {
                Picture::Single(s)
                | Picture::Pbp(s, ..)
                | Picture::Pip(s, ..)
                | Picture::TrueSplit(_, s) => s,
            };
            let split = if dev.startup.is_r45w_30() {
                // A failed probe is not evidence that True Split is off;
                // explicitly clear it as part of the safe single sequence.
                indexed(&dev.monitor, catalog::TRUE_SPLIT_FEATURE, dev.events).unwrap_or(1)
            } else {
                0
            };
            dev.single(source, split)?;
            match picture {
                Picture::Single(_) => {}
                Picture::Pbp(l, r, layout) => dev.pbp(l, r, Some(layout))?,
                Picture::Pip(m, i, rect) => dev.pip(m, i, rect)?,
                Picture::TrueSplit(v, _) => {
                    dev.set_indexed(catalog::TRUE_SPLIT_FEATURE, v)?;
                    thread::sleep(Duration::from_secs(6));
                }
            }
        }
    }
    Ok(())
}

fn verify_picture(
    picture: Picture,
    values: &BTreeMap<u8, VcpValue>,
    split: Option<u16>,
    supports_split: bool,
) -> bool {
    if let Picture::TrueSplit(v, source) = picture {
        return split == Some(v) && source_of(values) == Some(source);
    }
    if supports_split && split != Some(0) {
        return false;
    }
    let mode = catalog::multi_mode(value(values, 0xf4));
    match picture {
        Picture::Single(source) => mode == MultiMode::Off && source_of(values) == Some(source),
        Picture::Pbp(l, r, layout) => {
            mode == MultiMode::PictureByPicture
                && pair_of(values) == Some((l, r))
                && value(values, 0xf5) == Some(layout)
        }
        Picture::Pip(m, i, rect) => {
            mode == MultiMode::PictureInPicture
                && pair_of(values) == Some((m, i))
                && rectangle(values) == Some(rect)
        }
        Picture::TrueSplit(..) => unreachable!(),
    }
}

fn readback(dev: &mut Device<'_>, target: Restore, kept: Option<Change>) -> bool {
    if let Err(e) = dev.reconnect() {
        log(dev.events, e);
        match target {
            Restore::Link { index, .. } => {
                let _ = dev.events.send(Ev::Feature { index, value: None });
            }
            Restore::Picture(_) => {
                let _ = dev.events.send(Ev::Feature {
                    index: catalog::TRUE_SPLIT_FEATURE,
                    value: None,
                });
                let _ = dev.events.send(Ev::PreviewValues(BTreeMap::new()));
            }
        }
        let _ = dev.events.send(Ev::Displays(Displays::default()));
        return false;
    }
    let matched = match target {
        Restore::Link { index, value } => {
            let got = indexed(&dev.monitor, index, dev.events).ok();
            let _ = dev.events.send(Ev::Feature { index, value: got });
            let expected = match kept {
                Some(Change::Link(_, requested)) => requested,
                _ => value,
            };
            got == Some(expected)
        }
        Restore::Picture(picture) => {
            let values = ddc::read(dev.monitor.display, &MODES);
            let supports = dev.startup.is_r45w_30();
            let split = supports
                .then(|| indexed(&dev.monitor, catalog::TRUE_SPLIT_FEATURE, dev.events).ok())
                .flatten();
            let matches = match kept {
                None => verify_picture(picture, &values, split, supports),
                Some(Change::Single(source)) => {
                    verify_picture(Picture::Single(source), &values, split, supports)
                }
                Some(Change::Pip(main, inset, rect, _)) => {
                    verify_picture(Picture::Pip(main, inset, rect), &values, split, supports)
                }
                Some(Change::Pbp(left, right, layout)) => {
                    (!supports || split == Some(0))
                        && catalog::multi_mode(value(&values, 0xf4)) == MultiMode::PictureByPicture
                        && pair_of(&values) == Some((left, right))
                        && layout.is_none_or(|v| value(&values, 0xf5) == Some(v))
                }
                Some(Change::Layout(layout)) => {
                    split.unwrap_or(0) == 0
                        && catalog::multi_mode(value(&values, 0xf4)) == MultiMode::PictureByPicture
                        && value(&values, 0xf5) == Some(layout)
                }
                Some(Change::TrueSplit(value)) => split == Some(value),
                Some(Change::Link(..)) => unreachable!(),
            };
            if supports {
                let _ = dev.events.send(Ev::Feature {
                    index: catalog::TRUE_SPLIT_FEATURE,
                    value: split,
                });
            }
            let _ = dev.events.send(Ev::PreviewValues(values));
            matches
        }
    };
    let _ = dev
        .events
        .send(Ev::Displays(topology::scan(&dev.monitor.connector)));
    matched
}

pub(super) fn run(
    cmd: Cmd,
    id: u64,
    baseline: Option<&Baseline>,
    current: &mut Option<Monitor>,
    commands: &Receiver<Cmd>,
    events: &Sender<Ev>,
) {
    let _ = events.send(Ev::Busy(true));
    let _ = events.send(Ev::PreviewStarted);
    let result = transaction(cmd, id, baseline, current, commands, events);
    if let Err(error) = result {
        log(events, error);
        notice(events, Key::PreviewUnavailable, true);
    }
    let _ = events.send(Ev::PreviewFinished);
    let _ = events.send(Ev::Busy(false));
}

fn transaction(
    cmd: Cmd,
    id: u64,
    baseline: Option<&Baseline>,
    current: &mut Option<Monitor>,
    commands: &Receiver<Cmd>,
    events: &Sender<Ev>,
) -> Result<(), String> {
    let base = baseline
        .filter(|_| current.is_some())
        .ok_or("No startup monitor snapshot")?;
    let change = Change::parse(cmd).ok_or("Missing or invalid inputs for monitor preview")?;
    let monitor = ddc::detect_same(&base.monitor)?;
    if !current
        .as_ref()
        .is_some_and(|m| ddc::same_identity(&monitor, m))
    {
        return Err("Current monitor does not match the startup snapshot".into());
    }
    let mut dev = Device {
        monitor,
        startup: &base.monitor,
        events,
    };
    let (target, all_outputs, mode, source, split) = match change {
        Change::Link(index, _) => {
            let value = *base
                .indexed
                .get(&index)
                .ok_or("Missing startup indexed setting")?;
            (
                Restore::Link { index, value },
                false,
                MultiMode::Unknown,
                None,
                0,
            )
        }
        _ => {
            let picture = base.picture().ok_or("Incomplete startup picture state")?;
            let live = ddc::read(dev.monitor.display, &[0x60, 0xf4]);
            let mode = catalog::multi_mode(value(&live, 0xf4));
            let source = source_of(&live);
            if mode == MultiMode::Unknown {
                return Err("Current picture mode is unknown".into());
            }
            let split = if base.monitor.is_r45w_30() {
                indexed(&dev.monitor, catalog::TRUE_SPLIT_FEATURE, events)?
            } else {
                0
            };
            if matches!(change, Change::Layout(_))
                && (split != 0 || mode != MultiMode::PictureByPicture)
            {
                return Err("Cannot change layout without ordinary PBP".into());
            }
            if matches!(change, Change::TrueSplit(v) if v != 0)
                && !source.is_some_and(|s| (0x31..=0x3f).contains(&s))
            {
                return Err("True Split requires the current USB-C input".into());
            }
            let all = split != 0
                || matches!(picture, Picture::TrueSplit(..))
                || matches!(change, Change::TrueSplit(_));
            (Restore::Picture(picture), all, mode, source, split)
        }
    };
    if !base
        .desktop
        .as_ref()
        .is_some_and(|d| d.can_restore(&base.monitor.connector, all_outputs))
    {
        return Err(
            "Startup desktop configuration cannot be restored for the affected outputs".into(),
        );
    }
    if change.lock(&dev.monitor) {
        notice(events, Key::ErrLocked, true);
        return Ok(());
    }
    let applied = change.apply(&mut dev, mode, source, split);
    let keep = match applied {
        Ok(()) => {
            let deadline = Instant::now() + WINDOW;
            let _ = events.send(Ev::PreviewReady { id, deadline });
            wait_for_keep(commands, id, deadline)
        }
        Err(e) => {
            log(events, e);
            false
        }
    };
    if keep {
        let verified = readback(&mut dev, target, Some(change));
        notice(
            events,
            if verified {
                Key::PreviewKept
            } else {
                Key::WriteUnconfirmed
            },
            !verified,
        );
    } else {
        let _ = events.send(Ev::PreviewRestoring);
        let mut firmware = restore(&mut dev, target);
        if let Err(e) = &firmware {
            log(events, e.clone());
            firmware = restore(&mut dev, target);
        }
        let desktop = base
            .desktop
            .as_ref()
            .expect("desktop preflight")
            .restore(&base.monitor.connector, all_outputs);
        let matched = readback(&mut dev, target, None);
        if !matched {
            log(
                events,
                "Startup monitor settings did not match readback".into(),
            );
        }
        for error in [firmware.err(), desktop.as_ref().err().cloned()]
            .into_iter()
            .flatten()
        {
            log(events, error);
        }
        if matched && desktop.is_ok() {
            notice(events, Key::PreviewReverted, false);
        } else {
            notice(events, Key::PreviewRestoreFailed, true);
        }
    }
    *current = Some(dev.monitor);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::mpsc;

    #[test]
    fn only_a_current_timely_keep_stops_rollback() {
        let (tx, rx) = mpsc::channel();
        tx.send(Cmd::PreviewDecision { id: 1, keep: true }).unwrap();
        tx.send(Cmd::PreviewDecision { id: 2, keep: true }).unwrap();
        assert!(wait_for_keep(&rx, 2, Instant::now() + WINDOW));
        tx.send(Cmd::PreviewDecision { id: 2, keep: true }).unwrap();
        assert!(!wait_for_keep(
            &rx,
            2,
            Instant::now() - Duration::from_millis(1)
        ));
        assert!(!wait_for_keep(
            &rx,
            3,
            Instant::now() + Duration::from_millis(10)
        ));
        tx.send(Cmd::CancelPreview).unwrap();
        assert!(!wait_for_keep(&rx, 3, Instant::now() + WINDOW));
        drop(tx);
        assert!(!wait_for_keep(&rx, 3, Instant::now() + WINDOW));
    }

    #[test]
    fn mock_worker_confirmation_and_rollback() {
        const CHILD: &str = "LEGION_PREVIEW_TEST_CHILD";
        if std::env::var_os(CHILD).is_none() {
            let state =
                std::env::temp_dir().join(format!("legion-preview-test-{}", std::process::id()));
            std::fs::create_dir(&state).unwrap();
            let mock = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tools/mock");
            let path = std::env::join_paths(std::iter::once(mock).chain(std::env::split_paths(
                &std::env::var_os("PATH").unwrap_or_default(),
            )))
            .unwrap();
            let run = |scenario, stale_single| {
                let scenario_state = state.join(scenario);
                std::fs::create_dir(&scenario_state).unwrap();
                let output = std::process::Command::new(std::env::current_exe().unwrap())
                    .args([
                        "--exact",
                        "worker::preview::tests::mock_worker_confirmation_and_rollback",
                        "--nocapture",
                    ])
                    .env(CHILD, scenario)
                    .env("PATH", &path)
                    .env("LEGION_MOCK_SCENARIO", scenario)
                    .env("LEGION_MOCK_CONNECTOR", "card1-DP-2")
                    .env("LEGION_MOCK_DESKTOP_MODE", "8")
                    .env("LEGION_MOCK_STATE_DIR", &scenario_state)
                    .env("LEGION_MOCK_STALE_SINGLE", stale_single)
                    .env("LEGION_MOCK_DROP_SINGLE_LINK", stale_single)
                    .env_remove("LEGION_MOCK_FAIL_SELECTOR")
                    .env_remove("LEGION_MOCK_LOCK_REPLY")
                    .output()
                    .unwrap();
                for entry in std::fs::read_dir(&scenario_state).unwrap() {
                    std::fs::remove_file(entry.unwrap().path()).unwrap();
                }
                std::fs::remove_dir(&scenario_state).unwrap();
                output
            };
            let pbp = run("pbp-32:9", "1");
            // Fail fast when the close-PBP regression fails.
            let single = pbp.status.success().then(|| run("single-32:9", "0"));
            std::fs::remove_dir(&state).unwrap();
            for output in std::iter::once(pbp).chain(single) {
                let stdout = String::from_utf8_lossy(&output.stdout);
                assert!(
                    output.status.success() && stdout.contains("1 passed"),
                    "{stdout}\n{}",
                    String::from_utf8_lossy(&output.stderr)
                );
            }
            return;
        }
        let state = std::path::PathBuf::from(std::env::var_os("LEGION_MOCK_STATE_DIR").unwrap());
        let stored = |name| {
            std::fs::read_to_string(state.join(name))
                .unwrap()
                .trim()
                .to_ascii_lowercase()
        };
        assert_eq!(ddc::detect().unwrap().serial, "MOCK0001");
        let worker = Worker::spawn();
        let finish = |decision: Option<bool>| {
            let mut notices = Vec::new();
            let mut ready = None;
            loop {
                match worker.rx.recv_timeout(Duration::from_secs(30)).unwrap() {
                    Ev::PreviewReady { id, deadline } => {
                        assert!(ready.replace(deadline).is_none());
                        assert!(deadline.saturating_duration_since(Instant::now()) <= WINDOW);
                        if let Some(keep) = decision {
                            worker.tx.send(Cmd::PreviewDecision { id, keep }).unwrap();
                        }
                    }
                    Ev::PreviewRestoring if decision.is_none() => {
                        assert!(Instant::now() >= ready.expect("15-second preview started"));
                    }
                    Ev::Log(LogLine::Text(message)) => eprintln!("{message}"),
                    Ev::Notice(key, _, _) => notices.push(key),
                    Ev::Conn(Conn::Err(e)) => panic!("{e}"),
                    Ev::Busy(false) => return (ready, notices),
                    _ => {}
                }
            }
        };
        worker.tx.send(Cmd::Init).unwrap();
        finish(None);
        if std::env::var(CHILD).as_deref() == Ok("pbp-32:9") {
            let single = || {
                worker
                    .tx
                    .send(Cmd::DisableMultiView { source: Some(0x31) })
                    .unwrap();
            };
            single();
            let (ready, notices) = finish(Some(false));
            assert!(ready.is_some(), "revert must be offered after PBP closes");
            assert_eq!(notices, [Key::PreviewReverted]);
            assert_eq!(stored("single-link"), "resumed");
            assert_eq!(stored("f4"), "0200");
            assert_eq!(stored("60"), "1131");

            single();
            let (ready, notices) = finish(Some(true));
            assert!(ready.is_some(), "keep must be offered after PBP closes");
            assert_eq!(notices, [Key::PreviewKept]);
            assert_eq!(stored("single-link"), "resumed");
            assert_eq!(stored("f4"), "0000");
            assert_eq!(stored("60"), "31");
            return;
        }
        let feature = |index, value| worker.tx.send(Cmd::SetFeature { index, value }).unwrap();
        feature(catalog::DP_VERSION_FEATURE, 0);
        assert_eq!(finish(Some(true)).1, [Key::PreviewKept]);
        assert_eq!(stored("f7-000b"), "00");
        worker.tx.send(Cmd::Refresh).unwrap();
        finish(None);
        feature(catalog::DP_VERSION_FEATURE, 0);
        assert_eq!(finish(None).1, [Key::PreviewReverted]);
        assert_eq!(stored("f7-000b"), "01");
        feature(catalog::USB_SPEED_FEATURE, 0);
        assert_eq!(finish(Some(false)).1, [Key::PreviewReverted]);
        assert_eq!(stored("f7-000d"), "02");

        for command in [
            Cmd::ApplySplit {
                left: 0x31,
                right: 0x11,
                layout: Some(0x0101),
                enable_pbp: true,
            },
            Cmd::ApplyPip {
                corner: (2560, 0, 5120, 720),
                main: Some(0x31),
                source: Some(0x11),
                leave_pbp: false,
            },
            Cmd::SetFeature {
                index: catalog::TRUE_SPLIT_FEATURE,
                value: 1,
            },
        ] {
            worker.tx.send(command).unwrap();
            assert_eq!(finish(Some(false)).1, [Key::PreviewReverted]);
            assert_eq!(stored("f4"), "0000");
            assert_eq!(u16::from_str_radix(&stored("60"), 16).unwrap(), 0x31);
            assert_eq!(stored("desktop-mode"), "8");
        }
        assert_eq!(stored("f7-0015"), "00");
    }

    #[test]
    fn missing_status_or_index_never_confirms_startup_picture() {
        let mut observed = BTreeMap::from([(
            0x60,
            VcpValue {
                value: 0x31,
                max: 0x31,
            },
        )]);
        assert!(!verify_picture(
            Picture::Single(0x31),
            &observed,
            Some(0),
            true
        ));
        observed.insert(0xf4, VcpValue::default());
        assert!(!verify_picture(
            Picture::Single(0x31),
            &observed,
            None,
            true
        ));
        assert!(verify_picture(
            Picture::Single(0x31),
            &observed,
            Some(0),
            true
        ));
    }
}
