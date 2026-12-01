pub mod app_updates;
pub mod host_identity;
pub mod main_window;
pub mod pet_surface;
pub mod permissions;
pub mod process_limits;

#[cfg(target_os = "macos")]
pub mod macos_window;

#[cfg(target_os = "macos")]
pub mod power;

pub mod notice_activation;
pub mod window_drawer;

pub(crate) mod workbench_actions;
