use super::*;

impl App {
    pub(in crate::tui) fn live_visible(&self) -> bool {
        !matches!(self.active.surface, Some(Surface::Picker(_)))
    }

    pub(super) fn flush_transcript(&mut self) {
        let completed = self.active.transcript.flush_frame();
        self.append_display(completed);
    }

    pub(in crate::tui) fn refresh_screen(&mut self) {
        self.invalidate_paint();
        self.active.paint.refresh = true;
    }

    pub(super) fn invalidate_paint(&mut self) {
        self.active.paint.record(None);
        self.active.scrollback.cancel_click();
        self.active.scrollback.clear_hover();
        if let Some(pane) = &mut self.active.agents {
            pane.scrollback.cancel_click();
            pane.scrollback.clear_hover();
        }
    }

    pub(super) fn resize_pending(&mut self) {
        self.invalidate_paint();
        self.active.paint.resized_at = Some(Instant::now());
    }

    pub(super) fn conversation_painted(&self) -> bool {
        self.active
            .paint
            .last
            .as_ref()
            .is_some_and(|frame| frame.conversation && self.frame_size_matches(frame))
    }

    pub(in crate::tui) fn pending_diagnostic(&mut self) -> Option<Arc<String>> {
        let line = crate::terminal_text::pending_line()?;
        self.set_status(StatusKind::Warning, line.as_str());
        Some(line)
    }

    pub(super) fn prepare_frame(&mut self) {
        self.animation_mut().advance();
        if let Some(turn) = &mut self.active.turn {
            turn.progress.tick();
        }
        self.active.status.expire();
        if self.drawable() {
            self.flush_transcript();
            let tick = self.animation().tick;
            if let Some((viewer, transcript, status)) = self.active.viewer() {
                viewer.prepare(
                    self.size,
                    transcript.details(),
                    &transcript.live_tools,
                    status,
                );
            } else if self.active.surface.is_none()
                && let Some(pane) = &mut self.active.agents
            {
                if pane.needs_history() {
                    self.sync_agents(0);
                } else {
                    pane.prepare(self.size.width, tick, &mut self.active.status);
                }
            } else if self.live_visible() {
                self.active.transcript.prepare_tail(self.size.width, tick);
                self.active
                    .scrollback
                    .prepare(self.size.width, &self.active.transcript);
                self.active
                    .scrollback
                    .prepare_search(&self.active.transcript, &mut self.active.status);
            }
        } else {
            self.animation_mut().visible = false;
            if self.size.width == 0 || self.size.height < 3 && !self.confirmation_active() {
                self.active.paint.resized_at = None;
            }
        }
    }

    pub(super) fn painted(&mut self, painted: Option<view::Painted>) {
        if let Some(painted) = &painted {
            self.animation_mut().visible = painted.spinner_visible;
            self.active.paint.resized_at = None;
        } else {
            self.animation_mut().visible = false;
            self.active.scrollback.cancel_click();
            self.active.scrollback.clear_hover();
            if let Some(pane) = &mut self.active.agents {
                pane.scrollback.cancel_click();
                pane.scrollback.clear_hover();
            }
        }
        if let Some(painted) = &painted
            && painted.review
            && let Some(confirm) = self.confirm_mut()
        {
            confirm.painted = Some(painted.stamp);
        }
        if let Some(Surface::Viewer { viewer, .. }) = &mut self.active.surface {
            viewer.painted(painted.as_ref().map(|painted| painted.stamp));
        }
        self.active.paint.record(painted);
    }

    pub(super) fn resized(&mut self, size: ratatui::layout::Size) {
        if size != self.size {
            self.size = size;
            self.sync_agents(0);
            self.active
                .scrollback
                .resize(size.width, &self.active.transcript);
            if let Some(pane) = &mut self.active.agents {
                pane.resize(size.width);
            }
            self.animation_mut().visible = false;
            self.resize_pending();
        }
    }

    pub(super) fn confirmation_active(&self) -> bool {
        matches!(&self.active.surface, Some(Surface::Approval(_)))
            || matches!(&self.active.surface, Some(Surface::Picker(picker)) if picker.confirmation_active())
    }

    fn confirm_mut(&mut self) -> Option<&mut Confirm> {
        match &mut self.active.surface {
            Some(Surface::Approval(a)) => Some(&mut a.confirm),
            Some(Surface::Picker(picker)) => picker.confirm_mut(),
            _ => None,
        }
    }
    fn frame_size_matches(&self, frame: &view::Painted) -> bool {
        let size = (self.size.width, self.size.height);
        self.active.paint.resized_at.is_none()
            && frame.stamp.size == size
            && frame
                .terminal_size
                .is_none_or(|probe| probe().ok() == Some(size))
    }

    pub(super) fn review_stamp(&self) -> Option<view::FrameStamp> {
        let frame = self.active.paint.last.as_ref()?;
        self.frame_size_matches(frame).then_some(frame.stamp)
    }

    pub(in crate::tui) fn drawable(&self) -> bool {
        let size = self.size;
        size.width > 0
            && size.height > 0
            && (size.height >= 3 || self.confirmation_active())
            && self
                .active
                .paint
                .resized_at
                .is_none_or(|since| since.elapsed() >= Duration::from_millis(75))
    }

    pub(in crate::tui) fn draw(
        &mut self,
        screen: &mut Screen,
        running_jobs: usize,
    ) -> io::Result<view::Painted> {
        synchronized(screen, |screen| {
            let size = self.size;
            if self.active.paint.refresh
                || self.active.paint.resized_at.is_some()
                || screen.get_frame().area().as_size() != size
            {
                screen.resize((ratatui::layout::Position::ORIGIN, size).into())?;
                self.active.paint.refresh = false;
            }
            let mut painted = self.render_frame(screen, running_jobs)?;
            painted.terminal_size = Some(crate::tui::input::size);
            Ok(painted)
        })
    }

    pub(in crate::tui) fn deadline(
        &self,
        dirty: bool,
        frame: Instant,
        spin: Instant,
    ) -> Option<Instant> {
        [
            dirty.then_some(frame),
            self.spinning().then_some(spin),
            self.active.status.until(),
            self.active
                .paint
                .resized_at
                .filter(|_| self.size.width > 0 && self.size.height > 0)
                .map(|at| at + Duration::from_millis(75)),
        ]
        .into_iter()
        .flatten()
        .min()
        .map(|at| at.max(frame))
    }

    pub(in crate::tui) fn spinning(&self) -> bool {
        self.animation().visible && matches!(self.active.surface, None | Some(Surface::Approval(_)))
    }

    pub(in crate::tui) fn ambient_glide(&self) -> bool {
        self.active.surface.is_none()
            && !self.active.paint.logo.is_empty()
            && self.conversation_painted()
            && !self.spinning()
    }

    pub(super) fn animation(&self) -> &Animation {
        self.active
            .turn
            .as_ref()
            .map_or(&self.active.paint.idle_animation, |turn| &turn.animation)
    }

    pub(super) fn animation_mut(&mut self) -> &mut Animation {
        self.active
            .turn
            .as_mut()
            .map_or(&mut self.active.paint.idle_animation, |turn| {
                &mut turn.animation
            })
    }
}
