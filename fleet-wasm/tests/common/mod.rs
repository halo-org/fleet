use core::{convert::Infallible, future};
use fleet_wasm::WasmCallState;
use std::{
    collections::BTreeMap,
    sync::{Arc, Mutex},
};

#[derive(Clone, Default)]
pub struct Checkpoint(pub Arc<Mutex<Option<Vec<u8>>>>);

/// Keeps checkpoints between invocations without running an agent.
pub fn call_state() -> WasmCallState {
    let calls = Mutex::new(BTreeMap::<_, Checkpoint>::new());
    WasmCallState::new(move |agent, call| {
        calls
            .lock()
            .unwrap()
            .entry((agent, call))
            .or_default()
            .clone()
    })
}

impl fleet_kit::CallState for Checkpoint {
    type Error = Infallible;

    fn get(&self) -> impl Future<Output = Result<Option<Vec<u8>>, Self::Error>> + Send {
        future::ready(Ok(self.0.lock().unwrap().clone()))
    }

    fn checkpoint(&self, bytes: &[u8]) -> impl Future<Output = Result<(), Self::Error>> + Send {
        *self.0.lock().unwrap() = Some(bytes.to_vec());
        future::ready(Ok(()))
    }
}
