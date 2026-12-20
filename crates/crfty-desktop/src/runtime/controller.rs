//! A window owns its subscription. Only a standalone window owns engine shutdown.

use crfty_core::SessionState;
use crfty_engine::{
    coordinator::{EngineConnection, EngineOwner, EngineRuntime, SleepPolicy, UserCommandSender},
    driver::read_model::ReadHealth,
};
use eframe::egui;

use super::{EventDrain, Model, Task};

#[derive(Default)]
pub(crate) enum Controller {
    #[default]
    Offline,
    Starting(Box<Task<EngineRuntime>>),
    Connected {
        connection: EngineConnection,
        owner: Option<Box<EngineOwner>>,
        submissions_enabled: bool,
    },
}

impl Controller {
    pub(crate) fn start(context: &egui::Context, model: &mut Model) -> Self {
        let repaint = context.clone();
        match Task::spawn(context, "startup", move || {
            crfty_engine::startup::start_engine(
                SleepPolicy::Inhibit,
                Default::default(),
                move || repaint.request_repaint(),
            )
        }) {
            Ok(task) => Self::Starting(Box::new(task)),
            Err(error) => {
                model.read.health = ReadHealth::Fatal(error);
                Self::Offline
            }
        }
    }

    pub(crate) fn attach(connection: EngineConnection, owner: Option<EngineOwner>) -> Self {
        Self::Connected {
            connection,
            owner: owner.map(Box::new),
            submissions_enabled: true,
        }
    }

    pub(crate) fn commands(&self) -> Option<&UserCommandSender> {
        match self {
            Self::Connected {
                connection,
                submissions_enabled: true,
                ..
            } => Some(&connection.commands),
            _ => None,
        }
    }

    // A local History read can succeed even after the command channel closes.
    pub(crate) fn history(&self) -> Option<&UserCommandSender> {
        match self {
            Self::Connected { connection, .. } => Some(&connection.commands),
            _ => None,
        }
    }

    pub(crate) fn owns_engine(&self) -> bool {
        matches!(self, Self::Connected { owner: Some(_), .. })
    }

    pub(crate) fn needs_stop(&self, model: &Model) -> bool {
        self.owns_engine()
            && model.read.session != SessionState::Idle
            && !matches!(model.read.health, ReadHealth::Fatal(_))
    }

    /// True once generation-sensitive replies and close decisions can use the model.
    pub(crate) fn poll(&mut self, context: &egui::Context, model: &mut Model) -> bool {
        if let Self::Starting(task) = self
            && let Some(result) = task.poll(context)
        {
            *self = match result {
                Ok(engine) => {
                    let (owner, connection) = engine.into_parts();
                    Self::attach(connection, Some(owner))
                }
                Err(error) => {
                    model.read.health = ReadHealth::Fatal(error);
                    Self::Offline
                }
            };
        }
        let Self::Connected {
            connection,
            submissions_enabled,
            ..
        } = self
        else {
            return true;
        };
        let drained = model.drain_events(&connection.events, context);
        if matches!(drained, EventDrain::Disconnected)
            && !matches!(model.read.health, ReadHealth::Fatal(_))
        {
            model.read.health = ReadHealth::Reconnecting;
            match connection.reconnect_events() {
                Ok(true) => {}
                Ok(false) => context.request_repaint_after(std::time::Duration::from_millis(50)),
                Err(error) => {
                    tracing::error!(%error, "Engine event stream could not reconnect");
                    model.read.health =
                        ReadHealth::Fatal("The engine stopped unexpectedly.".to_owned());
                }
            }
        }
        *submissions_enabled = !matches!(
            model.read.health,
            ReadHealth::Reconnecting | ReadHealth::Fatal(_)
        );
        matches!(model.read.health, ReadHealth::Fatal(_))
            || (matches!(drained, EventDrain::CaughtUp) && *submissions_enabled)
    }

    #[cfg(test)]
    pub(crate) fn disconnect_events(&mut self) -> Result<(), &'static str> {
        let Self::Connected { connection, .. } = self else {
            return Err("missing engine");
        };
        connection.events = std::sync::mpsc::channel().1;
        Ok(())
    }
}
