//! A WebAssembly tool that runs JavaScript calling the tools of the agent's role.

#[cfg(any(target_arch = "wasm32", test))]
mod bindings;
#[cfg(any(target_arch = "wasm32", test))]
mod catalog;
#[cfg(target_arch = "wasm32")]
mod plugin;
#[cfg(target_arch = "wasm32")]
mod replay;
#[cfg(target_arch = "wasm32")]
mod script;
