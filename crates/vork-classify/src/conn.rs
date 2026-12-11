//! A connection to the node's storage daemon, connecting again once when
//! it restarted.

use libvork::{Client, Request, Response};
use std::path::PathBuf;

pub struct Conn {
    pub rt: tokio::runtime::Runtime,
    pub client: Client,
    pub store: PathBuf,
    pub token: Option<String>,
    pub via: Option<String>,
}

impl Conn {
    pub fn open(rt: &tokio::runtime::Runtime, store: &PathBuf, token: &Option<String>, via: &Option<String>) -> Result<Client, String> {
        rt.block_on(async {
            match token {
                Some(t) => Client::connect_app(store, t).await,
                None => Client::connect(store).await,
            }
        })
        .map(|c| c.via(via.clone()))
        .map_err(|e| e.to_string())
    }

    pub fn call(&mut self, req: Request) -> Result<Response, String> {
        let r = match self.rt.block_on(self.client.call(req.clone())) {
            Ok(r) => r,
            Err(_) => {
                // The daemon restarted: connect again once.
                self.client = Self::open(&self.rt, &self.store, &self.token, &self.via)?;
                self.rt.block_on(self.client.call(req)).map_err(|e| e.to_string())?
            }
        };
        match r {
            Response::Error { message } => Err(message),
            r => Ok(r),
        }
    }
}

impl Conn {
    /// A record as it is now; None if it's gone.
    pub fn record(&mut self, ns: &str, id: &str) -> Option<libvork::RecordView> {
        match self.call(Request::RecordGet { ns: ns.into(), id: id.into() }) {
            Ok(Response::Records { mut records }) => records.pop(),
            _ => None,
        }
    }

    /// Stores a block for `record` (a cover): its cap.
    pub fn put(&mut self, data: Vec<u8>, record: &str) -> Result<String, String> {
        match self.call(Request::Put { data, public: false, compress: false, publish: false, record: Some(record.into()) })? {
            Response::Put { cap } => Ok(cap),
            other => Err(format!("unexpected answer to Put: {other:?}")),
        }
    }

    /// Connects, as an app when `token` is given.
    pub fn connect(store: PathBuf, token: Option<String>, via: Option<String>) -> Result<Conn, String> {
        let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().map_err(|e| e.to_string())?;
        let client = Self::open(&rt, &store, &token, &via)?;
        Ok(Conn { rt, client, store, token, via })
    }
}
