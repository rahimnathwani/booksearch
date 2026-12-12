//! Send one file over magic-wormhole on a background thread.

use anyhow::{Context, Result};
use futures::FutureExt;
use magic_wormhole::{
    transfer,
    transit::{self, RelayHint},
    MailboxConnection, Wormhole,
};
use std::{
    path::PathBuf,
    sync::mpsc::{self, Receiver, Sender, TryRecvError},
    thread,
};

#[derive(Debug, Clone, PartialEq)]
pub enum Stage {
    /// Waiting for the receiver to enter the code.
    Waiting,
    /// The receiver joined; the two sides are setting up the transfer.
    Connected,
    Sending {
        sent: u64,
        total: u64,
    },
    Done,
    Failed(String),
}

enum Event {
    Code(String),
    Stage(Stage),
}

/// A transfer in progress. Dropping it cancels the transfer.
pub struct Share {
    pub file_name: String,
    /// The wormhole code, once the rendezvous server has allocated one.
    pub code: Option<String>,
    pub stage: Stage,
    events: Receiver<Event>,
    cancel: async_channel::Sender<()>,
}

impl Share {
    pub fn start(file: PathBuf) -> Self {
        let file_name = file
            .file_name()
            .map(|s| s.to_string_lossy().into_owned())
            .unwrap_or_else(|| "file".into());
        let (tx, events) = mpsc::channel();
        let (cancel, cancelled) = async_channel::bounded(1);
        let name = file_name.clone();
        thread::spawn(move || {
            let stage = match smol::block_on(send(file, name, &tx, cancelled)) {
                Ok(()) => Stage::Done,
                Err(e) => Stage::Failed(format!("{e:#}")),
            };
            let _ = tx.send(Event::Stage(stage));
        });
        Self {
            file_name,
            code: None,
            stage: Stage::Waiting,
            events,
            cancel,
        }
    }

    /// Apply what the transfer thread has reported. Returns true if anything changed.
    pub fn poll(&mut self) -> bool {
        let mut changed = false;
        loop {
            match self.events.try_recv() {
                Ok(Event::Code(code)) => self.code = Some(code),
                Ok(Event::Stage(stage)) => self.stage = stage,
                Err(TryRecvError::Empty) => break,
                Err(TryRecvError::Disconnected) => {
                    if !self.finished() {
                        self.stage = Stage::Failed("the transfer stopped unexpectedly".into());
                        changed = true;
                    }
                    break;
                }
            }
            changed = true;
        }
        changed
    }

    pub fn finished(&self) -> bool {
        matches!(self.stage, Stage::Done | Stage::Failed(_))
    }

    #[cfg(test)]
    pub fn stub(file_name: &str, code: Option<&str>, stage: Stage) -> Self {
        Self {
            file_name: file_name.into(),
            code: code.map(String::from),
            stage,
            events: mpsc::channel().1,
            cancel: async_channel::bounded(1).0,
        }
    }
}

impl Drop for Share {
    fn drop(&mut self) {
        let _ = self.cancel.try_send(());
    }
}

async fn send(
    path: PathBuf,
    file_name: String,
    tx: &Sender<Event>,
    cancelled: async_channel::Receiver<()>,
) -> Result<()> {
    let mailbox = MailboxConnection::create(transfer::APP_CONFIG, 2)
        .await
        .context("could not reach the wormhole rendezvous server")?;
    let _ = tx.send(Event::Code(mailbox.code().to_string()));

    let cancel = async move {
        let _ = cancelled.recv().await;
    }
    .shared();

    let wormhole = futures::select! {
        w = Wormhole::connect(mailbox).fuse() => w.context("could not connect to the receiver")?,
        () = cancel.clone().fuse() => return Ok(()),
    };
    let _ = tx.send(Event::Stage(Stage::Connected));

    let relay_hints = vec![RelayHint::from_urls(
        None,
        [transit::DEFAULT_RELAY_SERVER.parse()?],
    )?];
    let offer = transfer::offer::OfferSend::new_file_or_folder(file_name, path)
        .await
        .context("could not read the file")?;
    let progress = tx.clone();
    transfer::send(
        wormhole,
        relay_hints,
        transit::Abilities::ALL,
        offer,
        &|_info: transit::TransitInfo| {},
        move |sent, total| {
            let _ = progress.send(Event::Stage(Stage::Sending { sent, total }));
        },
        cancel,
    )
    .await
    .context("the transfer failed")?;
    Ok(())
}
