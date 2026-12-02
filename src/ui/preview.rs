use super::*;

const MODE_READBACK: [u8; 8] = [0x60, 0xf0, 0xf4, 0xf5, 0x95, 0x96, 0x97, 0x98];

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum Phase {
    #[default]
    Idle,
    Applying,
    Ready {
        id: u64,
        deadline: Instant,
    },
    Keeping,
    Restoring,
    Finished,
}

#[derive(Clone, Copy)]
enum CloseAfter {
    Preview,
    Rescue,
}

#[derive(Default)]
pub(super) struct Preview {
    phase: Phase,
    close_pending: Option<CloseAfter>,
    pub(super) restore_failed: bool,
}

impl Preview {
    pub(super) fn blocks_commands(&self) -> bool {
        self.phase != Phase::Idle
    }

    pub(super) fn has_notice(&self) -> bool {
        self.restore_failed && !self.blocks_commands()
    }

    pub(super) fn enqueued(&mut self) {
        self.phase = Phase::Applying;
        self.restore_failed = false;
    }

    pub(super) fn worker_started(&mut self) {
        if !self.blocks_commands() {
            self.enqueued();
        }
    }

    pub(super) fn worker_ready(&mut self, id: u64, deadline: Instant) {
        if self.phase == Phase::Applying {
            self.phase = Phase::Ready { id, deadline };
        }
    }

    pub(super) fn worker_restoring(&mut self) {
        self.phase = Phase::Restoring;
    }

    pub(super) fn worker_finished(&mut self) {
        self.phase = Phase::Finished;
    }

    pub(super) fn finish_when_idle(&mut self) -> bool {
        if self.phase != Phase::Finished {
            return false;
        }
        self.phase = Phase::Idle;
        true
    }
}

impl App {
    pub(super) fn merge_preview_values(&mut self, mut values: BTreeMap<u8, VcpValue>) {
        // Unlike a full refresh, this event only covers the mode readback
        // registers. Absence means a failed read within that subset, not an
        // invalidation of unrelated controls. Link-only previews send no patch.
        for code in MODE_READBACK {
            self.pending.remove(&code);
            if let Some(value) = values.remove(&code) {
                self.vals.insert(code, value);
            } else {
                self.partial_read |=
                    self.vals.remove(&code).is_some() || crate::ddc::CORE.contains(&code);
            }
        }
        self.refresh_preview_mode();
        if self.pip_rect_from_registers().is_some() {
            self.pip_corner = self.pip_corner_from_registers();
        }
        self.refresh_self_source();
        self.refresh_panel();
    }

    fn refresh_preview_mode(&mut self) {
        self.mode_hint = None;
        self.win_sources = catalog::window_sources(self.value(0xf0))
            .or_else(|| catalog::window_sources(self.value(0x60)))
            .map_or([0, 0], |(left, right)| [left, right]);
    }

    pub(super) fn preview_notice(&mut self, key: Key) {
        if matches!(
            key,
            Key::PreviewUnavailable
                | Key::PreviewKept
                | Key::PreviewReverted
                | Key::PreviewRestoreFailed
        ) || (self.preview.blocks_commands() && key == Key::ErrLocked)
        {
            // Mode/source hints can have been staged by the page before the
            // worker read back the real values (or rejected the command).
            self.refresh_preview_mode();
        }
        if key == Key::PreviewRestoreFailed {
            self.preview.restore_failed = true;
            self.rescue_status = Some((Key::PreviewRestoreFailed, true));
        }
    }

    fn send_preview_control(&mut self, cmd: Cmd) {
        if self.worker.tx.send(cmd).is_err() {
            // No more events can settle the in-flight change; don't claim it
            // was rolled back or leave the window impossible to close.
            self.preview_notice(Key::PreviewRestoreFailed);
            self.preview.phase = Phase::Idle;
            self.busy = false;
        }
    }

    fn cancel_preview(&mut self) {
        if matches!(self.preview.phase, Phase::Applying | Phase::Ready { .. }) {
            self.preview.phase = Phase::Restoring;
            self.send_preview_control(Cmd::CancelPreview);
        }
    }

    fn decide_preview(&mut self, keep: bool, now: Instant) {
        let Phase::Ready { id, deadline } = self.preview.phase else {
            return;
        };
        if now >= deadline {
            // The worker owns the timeout, even if the window cannot repaint.
            self.preview.phase = Phase::Restoring;
            return;
        }
        self.preview.phase = if keep {
            Phase::Keeping
        } else {
            Phase::Restoring
        };
        self.send_preview_control(Cmd::PreviewDecision { id, keep });
    }

    /// Return true when the OS is already closing an idle window; do not
    /// dispatch any monitor operation from the input in that frame.
    pub(super) fn intercept_preview_close(&mut self, ctx: &egui::Context) -> bool {
        if !ctx.input(|i| i.viewport().close_requested()) {
            return false;
        }
        let wait_for = if self.preview.blocks_commands() {
            CloseAfter::Preview
        } else if self.rescue_pending {
            CloseAfter::Rescue
        } else {
            return true;
        };
        ctx.send_viewport_cmd(egui::ViewportCommand::CancelClose);
        self.preview.close_pending = Some(wait_for);
        self.cancel_preview();
        false
    }

    pub(super) fn complete_preview_close(&mut self, ctx: &egui::Context) -> bool {
        if self.preview.blocks_commands() || self.rescue_pending {
            return false;
        }
        let can_close = match self.preview.close_pending.take() {
            Some(CloseAfter::Preview) => !self.preview.restore_failed,
            Some(CloseAfter::Rescue) => self.rescue_status == Some((Key::RescueRestored, false)),
            None => false,
        };
        if !can_close {
            return false;
        }
        ctx.send_viewport_cmd(egui::ViewportCommand::Close);
        true
    }

    pub(super) fn preview_escape(&mut self, ctx: &egui::Context) {
        if (self.preview.blocks_commands() || self.preview.has_notice())
            && ctx.input_mut(|i| i.consume_key(egui::Modifiers::NONE, egui::Key::Escape))
        {
            match self.preview.phase {
                Phase::Applying => self.cancel_preview(),
                Phase::Ready { .. } => self.decide_preview(false, Instant::now()),
                _ => {}
            }
        }
    }

    pub(super) fn preview_modal(&mut self, ctx: &egui::Context) {
        let phase = self.preview.phase;
        if phase == Phase::Idle && !self.preview.has_notice() {
            return;
        }
        let now = Instant::now();
        let action = egui::Modal::new(egui::Id::new("monitor-preview"))
            .frame(
                Frame::NONE
                    .fill(CARD)
                    .corner_radius(CornerRadius::same(12))
                    .inner_margin(Margin::same(20))
                    .stroke(Stroke::new(1.0_f32, BORDER)),
            )
            .show(ctx, |ui| {
                ui.set_width((ctx.screen_rect().width() - 56.0).min(420.0).max(0.0));
                ui.heading(self.t(if phase == Phase::Idle {
                    Key::PreviewRestoreFailedTitle
                } else {
                    Key::PreviewTitle
                }));
                ui.add_space(8.0);
                match phase {
                    Phase::Ready { deadline, .. } if deadline > now => {
                        let remaining = deadline.duration_since(now);
                        ui.label(self.tf(Key::PreviewCountdown, countdown_seconds(remaining)));
                        ctx.request_repaint_after(remaining.min(Duration::from_millis(100)));
                        ui.add_space(12.0);
                        ui.horizontal_wrapped(|ui| {
                            let revert = ui.button(self.t(Key::PreviewRevert)).clicked();
                            let keep = ui.button(self.t(Key::PreviewKeep)).clicked();
                            if revert {
                                Some(Action::Revert)
                            } else if keep {
                                Some(Action::Keep)
                            } else {
                                None
                            }
                        })
                        .inner
                    }
                    Phase::Idle => {
                        ui.label(self.t(Key::PreviewRestoreFailed));
                        ui.add_space(12.0);
                        ui.horizontal_wrapped(|ui| {
                            if ui.button(self.t(Key::StartupWarningRescue)).clicked() {
                                Some(Action::Rescue)
                            } else if ui.button(self.t(Key::PreviewDismiss)).clicked() {
                                Some(Action::Dismiss)
                            } else {
                                None
                            }
                        })
                        .inner
                    }
                    _ => {
                        ui.horizontal(|ui| {
                            ui.spinner();
                            ui.label(self.t(match phase {
                                Phase::Applying => Key::PreviewApplying,
                                Phase::Keeping => Key::PreviewKeeping,
                                _ => Key::PreviewRestoring,
                            }));
                        });
                        None
                    }
                }
            })
            .inner;

        match action {
            Some(Action::Keep) => self.decide_preview(true, Instant::now()),
            Some(Action::Revert) => self.decide_preview(false, Instant::now()),
            Some(Action::Rescue) => {
                self.section = Section::Rescue;
                self.preview.restore_failed = false;
            }
            Some(Action::Dismiss) => self.preview.restore_failed = false,
            None => {}
        }
    }
}

fn countdown_seconds(remaining: Duration) -> u64 {
    remaining.as_secs() + u64::from(remaining.subsec_nanos() != 0)
}

enum Action {
    Keep,
    Revert,
    Rescue,
    Dismiss,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn elapsed_deadline_is_never_rounded_down_early() {
        assert_eq!(countdown_seconds(Duration::from_millis(14_999)), 15);
        assert_eq!(countdown_seconds(Duration::from_nanos(1)), 1);
        assert_eq!(countdown_seconds(Duration::ZERO), 0);
    }
}
