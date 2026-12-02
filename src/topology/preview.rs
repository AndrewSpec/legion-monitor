//! Desktop settings captured before a monitor-mode preview.

use super::{kscreen, same_connector, xrandr, KScreenMode, KScreenRoot, XMode, XOutput};
use std::process::Command;

pub struct DesktopBaseline(Baseline);

enum Baseline {
    KScreen(KScreenRoot),
    XRandr(Vec<XOutput>),
}

impl DesktopBaseline {
    pub(super) fn kscreen(root: KScreenRoot) -> Self {
        Self(Baseline::KScreen(root))
    }

    pub(super) fn xrandr(outputs: Vec<XOutput>) -> Self {
        Self(Baseline::XRandr(outputs))
    }

    /// Checks the saved settings only. Restore still needs the required outputs
    /// and modes to be available after the monitor returns to its startup mode.
    pub fn can_restore(&self, connector: &str, all_outputs: bool) -> bool {
        self.validate_snapshot(connector, all_outputs).is_ok()
    }

    fn validate_snapshot(&self, connector: &str, all_outputs: bool) -> Result<(), String> {
        match &self.0 {
            Baseline::KScreen(saved) => kscreen_args(saved, saved, connector, all_outputs),
            Baseline::XRandr(saved) => xrandr_args(saved, saved, connector, all_outputs),
        }
        .map(|_| ())
    }

    fn restore_plan(
        &self,
        connector: &str,
        all_outputs: bool,
    ) -> Result<(&'static str, Vec<String>), String> {
        match &self.0 {
            Baseline::KScreen(saved) => {
                let current = kscreen().ok_or("cannot query KScreen to restore the desktop")?;
                Ok((
                    "kscreen-doctor",
                    kscreen_args(saved, &current, connector, all_outputs)?,
                ))
            }
            Baseline::XRandr(saved) => {
                let current = xrandr().ok_or("cannot query XRandR to restore the desktop")?;
                Ok((
                    "xrandr",
                    xrandr_args(saved, &current, connector, all_outputs)?,
                ))
            }
        }
    }

    /// Restores only the named startup connector, or all outputs recorded at
    /// startup for a preview that could change the whole desktop topology.
    pub fn restore(&self, connector: &str, all_outputs: bool) -> Result<(), String> {
        self.validate_snapshot(connector, all_outputs)?;
        let (program, args) = self.restore_plan(connector, all_outputs)?;
        if args.is_empty() {
            return Ok(());
        }
        let output = Command::new(program)
            .env("LC_ALL", "C")
            .args(args)
            .output()
            .map_err(|e| format!("{program}: {e}"))?;
        if !output.status.success() {
            return Err(format!(
                "{program} could not restore the desktop ({}): {}",
                output.status,
                String::from_utf8_lossy(&output.stderr).trim()
            ));
        }
        let (_, remaining) = self.restore_plan(connector, all_outputs)?;
        if !remaining.is_empty() {
            return Err(format!(
                "{program} desktop settings did not match startup after restore"
            ));
        }
        Ok(())
    }
}

/// The supplied connector must name exactly one startup-connected output even
/// in all-output mode. Unlike display reporting, rollback never falls back to
/// an arbitrary active external output.
fn startup_name<'a>(
    names: impl Iterator<Item = &'a str>,
    connector: &str,
) -> Result<&'a str, String> {
    let mut matches = names.filter(|name| same_connector(name, connector));
    let name = matches
        .next()
        .ok_or_else(|| format!("no startup desktop settings for connector {connector:?}"))?;
    if matches.next().is_some() {
        return Err(format!("ambiguous startup connector {connector:?}"));
    }
    Ok(name)
}

fn kscreen_args(
    saved: &KScreenRoot,
    current: &KScreenRoot,
    connector: &str,
    all_outputs: bool,
) -> Result<Vec<String>, String> {
    let target = startup_name(
        saved
            .outputs
            .iter()
            .filter(|o| o.connected)
            .map(|o| o.name.as_str()),
        connector,
    )?;
    let mut args = Vec::new();
    let mut disable = Vec::new();
    for old in saved
        .outputs
        .iter()
        .filter(|o| all_outputs || o.name == target)
    {
        let new = current
            .outputs
            .iter()
            .find(|o| o.connected && o.name == old.name);
        if !old.connected || !old.enabled {
            if new.is_some_and(|o| o.enabled) {
                disable.push(format!("output.{}.disable", old.name));
            }
            continue;
        }
        let old_mode = old
            .modes
            .iter()
            .find(|mode| {
                !mode.id.is_empty()
                    && mode.id == old.current_mode_id
                    && mode.size.width > 0
                    && mode.size.height > 0
                    && mode
                        .refresh_rate
                        .is_some_and(|hz| hz.is_finite() && hz > 0.0)
            })
            .ok_or_else(|| format!("no active startup mode recorded for {}", old.name))?;
        let new =
            new.ok_or_else(|| format!("startup desktop output {} is not connected", old.name))?;
        let matching = |mode: &&KScreenMode| {
            !mode.id.is_empty()
                && mode.size.width == old_mode.size.width
                && mode.size.height == old_mode.size.height
                && mode.refresh_rate == old_mode.refresh_rate
        };
        // Mode IDs can change after re-enumeration (or even be reused for a
        // different rate). Keep a matching active mode or prefer the old ID.
        if new.enabled
            && new
                .modes
                .iter()
                .filter(matching)
                .any(|mode| mode.id == new.current_mode_id)
        {
            continue;
        }
        let mut candidates = new.modes.iter().filter(matching);
        let mode = candidates
            .clone()
            .find(|mode| mode.id == old_mode.id)
            .or_else(|| {
                let first = candidates.next()?;
                candidates.next().is_none().then_some(first)
            })
            .ok_or_else(|| {
                format!(
                    "startup desktop mode for {} is unavailable or ambiguous",
                    old.name
                )
            })?;
        if !new.enabled {
            args.push(format!("output.{}.enable", old.name));
        }
        args.push(format!("output.{}.mode.{}", old.name, mode.id));
    }
    args.extend(disable);
    Ok(args)
}

fn active_xrandr_mode(output: &XOutput) -> Option<&XMode> {
    let mut active = output.modes.iter().filter(|mode| mode.active);
    let first = active.next()?;
    active.next().is_none().then_some(first)
}

fn xrandr_args(
    saved: &[XOutput],
    current: &[XOutput],
    connector: &str,
    all_outputs: bool,
) -> Result<Vec<String>, String> {
    let target = startup_name(
        saved
            .iter()
            .filter(|o| o.connected)
            .map(|o| o.name.as_str()),
        connector,
    )?;
    let mut args = Vec::new();
    let mut disable = Vec::new();
    for old in saved.iter().filter(|o| all_outputs || o.name == target) {
        let new = current.iter().find(|o| o.connected && o.name == old.name);
        if !old.connected || !old.enabled {
            if new.is_some_and(|o| o.enabled) {
                disable.extend(["--output".to_owned(), old.name.clone(), "--off".to_owned()]);
            }
            continue;
        }
        let mode = active_xrandr_mode(old).ok_or_else(|| {
            format!(
                "no unique active XRandR startup mode recorded for {}",
                old.name
            )
        })?;
        let new =
            new.ok_or_else(|| format!("startup XRandR output {} is not connected", old.name))?;
        let matching =
            |candidate: &XMode| candidate.name == mode.name && candidate.rate == mode.rate;
        if new.enabled && active_xrandr_mode(new).is_some_and(matching) {
            continue;
        }
        if !new.modes.iter().any(matching) {
            return Err(format!(
                "startup XRandR mode {} at {} Hz is unavailable for {}",
                mode.name, mode.rate, old.name
            ));
        }
        args.extend([
            "--output".to_owned(),
            old.name.clone(),
            "--mode".to_owned(),
            mode.name.clone(),
            "--rate".to_owned(),
            mode.rate.clone(),
        ]);
    }
    args.extend(disable);
    Ok(args)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::topology::parse_xrandr;

    #[test]
    fn kscreen_restores_size_rate_and_enabled_state_after_mode_ids_change() {
        let saved: KScreenRoot = serde_json::from_str(
            r#"{"outputs":[
            {"id":1,"name":"DP-2","connected":true,"enabled":true,"currentModeId":"7","modes":[
                {"id":"7","size":{"width":5120,"height":1440},"refreshRate":164.99}]},
            {"id":2,"name":"eDP-1","connected":true,"enabled":false},
            {"id":3,"name":"DP-3","connected":false,"enabled":false}
        ]}"#,
        )
        .unwrap();
        let current: KScreenRoot = serde_json::from_str(
            r#"{"outputs":[
            {"id":10,"name":"DP-2","connected":true,"enabled":false,"currentModeId":"7","modes":[
                {"id":"7","size":{"width":5120,"height":1440},"refreshRate":60},
                {"id":"8","size":{"width":5120,"height":1440},"refreshRate":164.99},
                {"id":"9","size":{"width":2560,"height":1440},"refreshRate":164.99}]},
            {"id":20,"name":"eDP-1","connected":true,"enabled":true},
            {"id":30,"name":"DP-3","connected":true,"enabled":true},
            {"id":40,"name":"DP-4","connected":true,"enabled":true}
        ]}"#,
        )
        .unwrap();
        assert_eq!(
            kscreen_args(&saved, &current, "card1-DP-2", false).unwrap(),
            ["output.DP-2.enable", "output.DP-2.mode.8"]
        );
        assert_eq!(
            kscreen_args(&saved, &current, "card1-DP-2", true).unwrap(),
            [
                "output.DP-2.enable",
                "output.DP-2.mode.8",
                "output.eDP-1.disable",
                "output.DP-3.disable"
            ]
        );
        assert!(kscreen_args(&saved, &saved, "DP-2", true)
            .unwrap()
            .is_empty());
        let baseline = DesktopBaseline::kscreen(saved);
        assert!(baseline.can_restore("card1-DP-2", true));
        assert!(!baseline.can_restore("DP-3", true));
        assert!(!baseline.can_restore("", true));
    }

    #[test]
    fn xrandr_restores_starred_mode_by_its_name_and_exact_reported_rate() {
        let saved = parse_xrandr(
            "DP-2 connected 5120x1440+0+0\n   5120x1440_custom 60.00+ 164.99*\neDP-1 connected\n   1920x1080 60.00+\nDP-3 disconnected\n",
        );
        let current = parse_xrandr(
            "DP-2 connected 5120x1440+0+0\n   5120x1440_custom 60.00*+ 164.99\neDP-1 connected 1920x1080+5120+0\n   1920x1080 60.00*+\nDP-3 connected 1920x1080+0+1440\n   1920x1080 60.00*+\n",
        );
        assert_eq!(
            xrandr_args(&saved, &current, "DP-2", true).unwrap(),
            [
                "--output",
                "DP-2",
                "--mode",
                "5120x1440_custom",
                "--rate",
                "164.99",
                "--output",
                "eDP-1",
                "--off",
                "--output",
                "DP-3",
                "--off"
            ]
        );
        let unrelated = parse_xrandr("DP-4 connected 5120x1440+0+0\n   5120x1440_custom 164.99*\n");
        assert!(xrandr_args(&saved, &unrelated, "DP-2", false).is_err());
        let missing_rate =
            parse_xrandr("DP-2 connected 5120x1440+0+0\n   5120x1440_custom 60.00*+\n");
        assert!(xrandr_args(&saved, &missing_rate, "DP-2", false).is_err());
    }

    #[test]
    fn preflight_requires_active_modes_only_for_affected_outputs() {
        let outputs = parse_xrandr(
            "DP-2 connected 5120x1440-0+0\n   5120x1440 164.99*+\neDP-1 connected 1920x1080+0+0\n   1920x1080 60.00+\n",
        );
        let baseline = DesktopBaseline::xrandr(outputs);
        assert!(baseline.can_restore("DP-2", false));
        assert!(!baseline.can_restore("DP-2", true));
        assert!(!baseline.can_restore("DP-3", false));
        assert!(!baseline.can_restore("DP-3", true));
    }
}
