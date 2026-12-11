//! WebAssembly tools that run JavaScript calling the tools of the agent's role.

#[cfg(any(target_arch = "wasm32", test))]
mod bindings;
#[cfg(any(target_arch = "wasm32", test))]
mod catalog;
#[cfg(any(target_arch = "wasm32", test))]
mod iteration;
#[cfg(target_arch = "wasm32")]
mod plugin;
#[cfg(target_arch = "wasm32")]
mod repeat;
#[cfg(target_arch = "wasm32")]
mod script;
