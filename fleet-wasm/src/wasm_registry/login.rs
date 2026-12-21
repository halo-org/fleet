//! Test-only adapter for the worker fixture's separate sign-in export.

use super::{WasmProvider, WasmState};
pub use exports::fleet::probe::login::{Action, Attempt, Phase, Rejection, Reply};

wasmtime::component::bindgen!({
    path: "tests/worker/login",
    world: "login-provider",
});

impl WasmProvider {
    pub(crate) async fn login(&self, action: Action) -> Result<Option<Attempt>, Rejection> {
        let fixture = self
            .authentication
            .as_ref()
            .expect("worker fixture exports authentication")
            .instance_pre();
        let instance =
            LoginProviderPre::new(fixture.clone()).expect("worker fixture exports login");
        let mut store = WasmState::new(self.environment.clone(), self.workers.clone())
            .into_store(instance.engine());
        let instance = instance
            .instantiate_async(&mut store)
            .await
            .expect("instantiate login fixture");
        store
            .run_concurrent(async |accessor| {
                instance
                    .fleet_probe_login()
                    .call_update(accessor, action)
                    .await
            })
            .await
            .flatten()
            .expect("run login fixture")
    }
}
