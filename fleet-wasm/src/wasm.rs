use crate::{
    WasmCapabilities, WasmEnvironment, WasmError, WasmProvider, WasmRequirements, WasmState,
    bindings::{
        agents, blobs, call_state, children, configuration, credentials, databases, inspection,
        media, process, registry, roles,
        setup::{SetupProvider, SetupProviderPre},
        skills, tool_access, tool_calls, websockets, workers, workspace_access,
    },
};
use core::time::Duration;
use fleet_core::JsonObject;
use std::{sync::Mutex, thread};
use wasmtime::{
    Config, Engine, InstanceAllocationStrategy,
    component::{Component, HasSelf, Linker, types::ComponentItem},
};

/// How often the epoch advances, and so how often ordinary calls yield.
const EPOCH_INTERVAL: Duration = Duration::from_millis(10);

/// A host for WebAssembly providers.
pub struct Wasm {
    engine: Engine,
    linker: Linker<WasmState>,
    worker_engine: Mutex<Option<Engine>>,
}

/// A compiled WebAssembly component.
#[derive(Clone)]
pub struct WasmComponent {
    component: Component,
    worker: Option<Component>,
}

impl Wasm {
    /// Creates a host with pooled resources.
    ///
    /// A thread advances the epoch every 10 milliseconds until the host and everything
    /// compiled or configured from it are dropped.
    ///
    /// # Errors
    ///
    /// Returns an error if the host cannot be initialized.
    pub fn new() -> Result<Self, WasmError> {
        let mut config = Config::new();
        config.wasm_component_model_async(true);
        config.epoch_interruption(true);
        config.allocation_strategy(InstanceAllocationStrategy::pooling());
        let engine = Engine::new(&config).map_err(WasmError::runtime)?;
        let epochs = engine.weak();
        thread::Builder::new()
            .name("fleet-wasm-epochs".into())
            .spawn(move || {
                loop {
                    thread::sleep(EPOCH_INTERVAL);
                    let Some(engine) = epochs.upgrade() else {
                        break;
                    };
                    engine.increment_epoch();
                }
            })
            .map_err(|error| WasmError::runtime(error.into()))?;
        let linker = Self::linker(&engine)?;

        Ok(Self {
            engine,
            linker,
            worker_engine: Mutex::new(None),
        })
    }

    /// Compiles a WebAssembly component and its worker variant, if exported.
    ///
    /// A core module is first encoded as a component from its embedded component type,
    /// such as the output of a `wit-bindgen` guest build.
    ///
    /// The ordinary variant checks the epoch and the worker variant uses fuel. Both variants
    /// are shared by providers configured from this component.
    ///
    /// # Errors
    ///
    /// Returns an error if the bytes are not a supported component or encodable module.
    pub fn compile(&self, bytes: &[u8]) -> Result<WasmComponent, WasmError> {
        let encoded;
        let bytes = if bytes.starts_with(b"\0asm\x01\0\0\0") {
            encoded = wit_component::ComponentEncoder::default()
                .module(bytes)
                .and_then(|encoder| encoder.validate(true).encode())
                .map_err(|error| WasmError::runtime(wasmtime::Error::from_anyhow(error)))?;
            encoded.as_slice()
        } else {
            bytes
        };
        let component = Component::new(&self.engine, bytes).map_err(WasmError::runtime)?;
        let worker = if component
            .get_export_index(None, "fleet:providers/worker@0.0.0")
            .is_some()
        {
            let engine = {
                let mut engine = self
                    .worker_engine
                    .lock()
                    .expect("worker engine lock is not poisoned");
                if engine.is_none() {
                    let mut config = self.engine.config().clone();
                    config.consume_fuel(true);
                    config.epoch_interruption(false);
                    *engine = Some(Engine::new(&config).map_err(WasmError::runtime)?);
                }
                engine
                    .as_ref()
                    .expect("worker engine is initialized")
                    .clone()
            };
            Some(Component::new(&engine, bytes).map_err(WasmError::runtime)?)
        } else {
            None
        };
        Ok(WasmComponent { component, worker })
    }

    /// Configures a provider from a compiled component.
    ///
    /// # Errors
    ///
    /// Returns an error if the component belongs to another host, has unsupported
    /// imports, has no supported provider interfaces or a directory cannot be opened.
    pub fn provider(
        &self,
        component: &WasmComponent,
        config: &JsonObject,
        capabilities: WasmCapabilities,
    ) -> Result<WasmProvider, WasmError> {
        let worker = if capabilities.workers {
            if component.worker.is_none()
                && component
                    .component
                    .component_type()
                    .imports(&self.engine)
                    .any(|(name, _)| name == "fleet:providers/workers@0.0.0")
            {
                return Err(WasmError::provider(
                    "component imports workers but does not export worker".into(),
                ));
            }
            component
                .worker
                .as_ref()
                .map(|worker| {
                    Self::linker(worker.engine())?
                        .instantiate_pre(worker)
                        .map_err(WasmError::runtime)
                })
                .transpose()?
        } else {
            None
        };
        WasmProvider::new(
            &component.component,
            &self.linker,
            worker,
            config,
            capabilities,
        )
    }

    /// Returns the JSON Schema of a component's provider configuration.
    ///
    /// Returns `None` if the component does not export `setup`. The component runs with an
    /// empty configuration and nothing granted.
    ///
    /// # Errors
    ///
    /// Returns an error if the component cannot run or returns an invalid JSON object.
    pub async fn schema(&self, component: &WasmComponent) -> Result<Option<JsonObject>, WasmError> {
        let Some((mut store, setup)) = self.setup(component, &JsonObject::new()).await? else {
            return Ok(None);
        };
        let schema = store
            .run_concurrent(async |accessor| {
                setup.fleet_providers_setup().call_schema(accessor).await
            })
            .await
            .flatten()
            .map_err(WasmError::runtime)?;
        Ok(Some(serde_json::from_str(&schema)?))
    }

    /// Returns the access a provider configuration requires.
    ///
    /// Returns `None` if the component does not export `setup`. The component runs with the
    /// configuration and nothing granted.
    ///
    /// # Errors
    ///
    /// Returns an error if the component cannot run or rejects the configuration.
    pub async fn requirements(
        &self,
        component: &WasmComponent,
        config: &JsonObject,
    ) -> Result<Option<WasmRequirements>, WasmError> {
        let Some((mut store, setup)) = self.setup(component, config).await? else {
            return Ok(None);
        };
        let requirements = store
            .run_concurrent(async |accessor| {
                setup
                    .fleet_providers_setup()
                    .call_requirements(accessor)
                    .await
            })
            .await
            .flatten()
            .map_err(WasmError::runtime)?
            .map_err(WasmError::provider)?;
        Ok(Some(requirements.into()))
    }

    async fn setup(
        &self,
        component: &WasmComponent,
        config: &JsonObject,
    ) -> Result<Option<(wasmtime::Store<WasmState>, SetupProvider)>, WasmError> {
        if component
            .component
            .get_export_index(None, "fleet:providers/setup@0.0.0")
            .is_none()
        {
            return Ok(None);
        }
        let instance = self
            .linker
            .instantiate_pre(&component.component)
            .and_then(SetupProviderPre::new)
            .map_err(WasmError::runtime)?;
        let environment = WasmEnvironment {
            config: serde_json::to_string(config)?.into(),
            ..WasmEnvironment::default()
        };
        let mut store = WasmState::new(environment, None).into_store(&self.engine);
        let setup = instance
            .instantiate_async(&mut store)
            .await
            .map_err(WasmError::runtime)?;
        Ok(Some((store, setup)))
    }

    fn linker(engine: &Engine) -> Result<Linker<WasmState>, WasmError> {
        let mut linker = Linker::new(engine);
        configuration::add_to_linker::<_, HasSelf<_>>(&mut linker, |state| state)
            .map_err(WasmError::runtime)?;
        wasmtime_wasi::p3::cli::add_to_linker(&mut linker).map_err(WasmError::runtime)?;
        wasmtime_wasi::p3::clocks::add_to_linker(&mut linker).map_err(WasmError::runtime)?;
        wasmtime_wasi::p3::random::add_to_linker(&mut linker).map_err(WasmError::runtime)?;
        wasmtime_wasi::p3::filesystem::add_to_linker(&mut linker).map_err(WasmError::runtime)?;
        wasmtime_wasi_http::p3::add_to_linker(&mut linker).map_err(WasmError::runtime)?;
        websockets::add_to_linker::<_, HasSelf<_>>(&mut linker, |state| state)
            .map_err(WasmError::runtime)?;
        workers::add_to_linker::<_, HasSelf<_>>(&mut linker, |state| state)
            .map_err(WasmError::runtime)?;
        children::add_to_linker::<_, HasSelf<_>>(&mut linker, |state| state)
            .map_err(WasmError::runtime)?;
        process::add_to_linker::<_, HasSelf<_>>(&mut linker, |state| state)
            .map_err(WasmError::runtime)?;
        credentials::add_to_linker::<_, HasSelf<_>>(&mut linker, |state| state)
            .map_err(WasmError::runtime)?;
        blobs::add_to_linker::<_, HasSelf<_>>(&mut linker, |state| state)
            .map_err(WasmError::runtime)?;
        databases::add_to_linker::<_, HasSelf<_>>(&mut linker, |state| state)
            .map_err(WasmError::runtime)?;
        media::add_to_linker::<_, HasSelf<_>>(&mut linker, |state| state)
            .map_err(WasmError::runtime)?;
        workspace_access::add_to_linker::<_, HasSelf<_>>(&mut linker, |state| state)
            .map_err(WasmError::runtime)?;
        roles::add_to_linker::<_, HasSelf<_>>(&mut linker, |state| state)
            .map_err(WasmError::runtime)?;
        skills::add_to_linker::<_, HasSelf<_>>(&mut linker, |state| state)
            .map_err(WasmError::runtime)?;
        inspection::add_to_linker::<_, HasSelf<_>>(&mut linker, |state| state)
            .map_err(WasmError::runtime)?;
        agents::add_to_linker::<_, HasSelf<_>>(&mut linker, |state| state)
            .map_err(WasmError::runtime)?;
        tool_calls::add_to_linker::<_, HasSelf<_>>(&mut linker, |state| state)
            .map_err(WasmError::runtime)?;
        call_state::add_to_linker::<_, HasSelf<_>>(&mut linker, |state| state)
            .map_err(WasmError::runtime)?;
        tool_access::add_to_linker::<_, HasSelf<_>>(&mut linker, |state| state)
            .map_err(WasmError::runtime)?;
        registry::add_to_linker::<_, HasSelf<_>>(&mut linker, |state| state)
            .map_err(WasmError::runtime)?;
        Ok(linker)
    }
}

impl WasmComponent {
    /// Returns the names of the imported interfaces that contain functions, in order.
    ///
    /// Names are as the component gives them, such as `wasi:http/client@0.3.0`.
    #[must_use]
    pub fn imports(&self) -> Vec<String> {
        let engine = self.component.engine();
        let mut imports: Vec<_> = self
            .component
            .component_type()
            .imports(engine)
            .filter(|(_, import)| {
                let ComponentItem::ComponentInstance(instance) = &import.ty else {
                    return false;
                };
                instance
                    .exports(engine)
                    .any(|(_, export)| matches!(export.ty, ComponentItem::ComponentFunc(_)))
            })
            .map(|(name, _)| name.to_owned())
            .collect();
        imports.sort();
        imports
    }
}

#[cfg(test)]
mod sprites;

#[cfg(test)]
mod websocket;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ordinary_components_do_not_consume_fuel() {
        let wasm = Wasm::new().unwrap();
        let component = wasm.compile(b"\0asm\x0d\0\x01\0").unwrap();
        let store = wasmtime::Store::new(component.component.engine(), ());

        assert!(store.get_fuel().is_err());
        assert!(component.worker.is_none());
    }
}
