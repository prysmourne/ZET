//! The pairing credential follows a saved computer when its verified port changes.
use super::*;

pub(super) struct ClientSession {
    pub session: Arc<Session>,
    stopping: bool,
    writing: Option<Job<()>>,
    write_error: Option<String>,
}

/// Only copy what a card can display. Full telemetry stays with the player.
pub(super) struct SessionCard {
    pub phase: &'static str,
    pub message: String,
    pub finished: bool,
    pub recording: bool,
    pub stopping: bool,
    pub writing: bool,
    pub write_error: Option<String>,
    pub saved_log: Option<PathBuf>,
}

impl SessionCard {
    pub fn can_connect(&self) -> bool {
        self.finished && !self.recording && !self.writing
    }

    pub fn can_record(&self) -> bool {
        !self.writing && (self.recording || self.phase == "connected" && !self.stopping)
    }
}

impl ClientSession {
    pub fn card(&self) -> SessionCard {
        self.session.inspect(|s| SessionCard {
            phase: s.phase,
            finished: s.finished,
            recording: s.recording,
            message: s.message.clone(),
            saved_log: s.saved_log.clone(),
            writing: self.writing.is_some(),
            write_error: if s.finished && !s.recording && s.saved_log.is_some() {
                // A final autosave can succeed after a manual save failed.
                None
            } else {
                self.write_error.clone()
            },
            stopping: self.stopping,
        })
    }

    pub fn busy(&self) -> bool {
        self.writing.is_some() || self.session.inspect(|s| !s.finished)
    }

    pub fn connecting(&self) -> bool {
        self.session
            .inspect(|s| !s.finished && s.phase != "connected")
    }

    pub fn disconnect(&mut self) {
        self.stopping = true;
        self.session.stop(String::new());
    }

    pub fn toggle_recording(&mut self, ctx: &Context) {
        if self.writing.is_none() {
            let session = self.session.clone();
            self.write_error = None;
            self.writing = Some(Job::start(ctx, async move {
                tokio::task::spawn_blocking(move || {
                    std::fs::create_dir_all(downloads()?).map_err(|e| e.to_string())?;
                    session.record()
                })
                .await
                .map_err(|e| e.to_string())?
            }));
        }
    }
}

impl Launcher {
    pub(super) fn client(&self, pc: &Computer) -> Option<&ClientSession> {
        self.clients.get(pc.credential.as_deref()?)
    }

    pub(super) fn client_mut(&mut self, pc: &Computer) -> Option<&mut ClientSession> {
        self.clients.get_mut(pc.credential.as_deref()?)
    }

    pub(super) fn connect(&mut self, ctx: &Context, pc: Computer) {
        let Some(key) = pc.credential.as_ref() else {
            self.open_add(ctx);
            return;
        };
        let previous = self.clients.get(key);
        if previous.is_some_and(|c| c.writing.is_some()) {
            return;
        }
        let start = || {
            Session::connect(
                &pc,
                self.settings.identity(),
                ClientVideo {
                    fps: self.settings.client_limit()?,
                    codec: self.settings.video_codec,
                    // The host fixes this size for the whole session.
                    resolution: Some(
                        self.settings
                            .stream_size(display_modes::game_display(&self.display_modes, ctx))?,
                    ),
                },
                previous.map(|c| &c.session),
                downloads()?,
            )
        };
        match start() {
            Ok(session) => {
                self.exit = ExitState::Running;
                session.set_debug_info(self.settings.show_debug_info);
                session.set_vsync(self.settings.vsync);
                #[cfg(target_os = "macos")]
                session.set_metalfx(self.settings.metalfx);
                let mut end = session.completion();
                let repaint = ctx.clone();
                tokio::spawn(async move {
                    let _ = end.wait_for(|done| *done).await;
                    repaint.request_repaint();
                });
                self.clients.insert(
                    key.clone(),
                    ClientSession {
                        session,
                        writing: None,
                        write_error: None,
                        stopping: false,
                    },
                );
                self.error = None;
                ctx.request_repaint();
            }
            Err(e) => self.error = Some(format!("{} · {e}", pc.name)),
        }
    }

    pub(super) fn set_computers(&mut self, computers: Vec<Computer>) {
        self.clients.retain(|key, client| {
            computers
                .iter()
                .any(|pc| pc.credential.as_ref() == Some(key))
                || !client.card().can_connect()
        });
        self.computers = computers;
    }

    pub(super) fn poll_clients(&mut self, ctx: &Context) {
        for client in self.clients.values_mut() {
            if let Some(result) = finished(&mut client.writing) {
                client.write_error = result.err();
            }
        }
        // The add dialog writes and returns its own address-book snapshot.
        // Serialize those writes with relocations so an older snapshot cannot
        // put a moved computer back under its previous address in the gallery.
        if self.book.is_none()
            && !matches!(self.dialog, Some(Dialog::Add(_)))
            && let Some(edit) = self
                .clients
                .values()
                .find_map(|c| c.session.take_address_change())
        {
            self.book = Some(Job::start(ctx, edit_book(edit)));
        }
    }

    pub(super) fn can_forget(&self, pc: &Computer) -> bool {
        self.client(pc)
            .is_none_or(|client| client.card().can_connect())
    }
}
