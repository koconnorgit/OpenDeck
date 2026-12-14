use crate::store::{NotProfile, Store};

use std::collections::HashMap;
use std::sync::LazyLock;

use active_win_pos_rs::get_active_window;
use sysinfo::{Pid, ProcessRefreshKind, ProcessesToUpdate, RefreshKind, System};
use tauri::{Emitter, Manager};
use tokio::sync::RwLock;

pub type ApplicationProfiles = HashMap<String, HashMap<String, String>>;
impl NotProfile for ApplicationProfiles {}

pub static APPLICATIONS: RwLock<Vec<String>> = RwLock::const_new(Vec::new());
pub static APPLICATION_PROFILES: LazyLock<RwLock<Store<ApplicationProfiles>>> = LazyLock::new(|| RwLock::new(Store::new("applications", &crate::shared::config_dir(), HashMap::new()).unwrap()));

pub static APPLICATION_PROCESSES: LazyLock<RwLock<HashMap<String, Vec<u32>>>> = LazyLock::new(|| RwLock::new(HashMap::new()));
pub static APPLICATION_PLUGINS: LazyLock<RwLock<HashMap<String, Vec<String>>>> = LazyLock::new(|| RwLock::new(HashMap::new()));

#[derive(Clone, serde::Serialize)]
pub struct SwitchProfileEvent {
	device: String,
	profile: String,
}

/// Record the newly focused application and switch to the profiles assigned to it.
async fn active_application_changed(app_name: String, previous: &mut String) {
	let app_handle = crate::APP_HANDLE.get().unwrap();

	if !app_name.trim().is_empty() && !app_name.to_lowercase().starts_with(&crate::shared::PRODUCT_NAME.to_lowercase()) {
		let mut applications = APPLICATIONS.write().await;
		if !applications.contains(&app_name) {
			applications.push(app_name.clone());
			let _ = app_handle.get_webview_window("main").unwrap().emit("applications", applications.clone());
		}
	}

	if app_name == *previous {
		return;
	}

	let application_profiles = &APPLICATION_PROFILES.read().await.value;
	let application = application_profiles.get(&app_name);
	let default = application_profiles.get("opendeck_default");
	// Collect the IDs first so no DashMap guard is held across the await below.
	let devices = crate::shared::DEVICES.iter().map(|value| value.key().clone()).collect::<Vec<_>>();
	for device in &devices {
		let Some(profile) = application.and_then(|d| d.get(device)).or(default.and_then(|d| d.get(device))) else {
			continue;
		};
		if crate::store::profiles::DEVICE_STORES.write().await.get_selected_profile(device).ok().as_ref() == Some(profile) {
			continue;
		}
		let _ = app_handle.get_webview_window("main").unwrap().emit(
			"switch_profile",
			SwitchProfileEvent {
				device: device.clone(),
				profile: profile.clone(),
			},
		);
	}
	*previous = app_name;
}

pub fn init_application_watcher() {
	tokio::spawn(async move {
		let mut previous = String::new();

		// On KWin Wayland, polling the active window stalls the compositor, so KWin pushes focus changes instead.
		#[cfg(target_os = "linux")]
		{
			let (sender, mut receiver) = tokio::sync::mpsc::unbounded_channel();
			if crate::kwin_watcher::start(sender).await {
				while let Some(app_name) = receiver.recv().await {
					active_application_changed(app_name, &mut previous).await;
				}
				return;
			}
		}

		loop {
			let app_name = match tokio::task::spawn_blocking(get_active_window).await {
				Ok(Ok(win)) => win.app_name,
				_ => String::new(),
			};
			active_application_changed(app_name, &mut previous).await;
			tokio::time::sleep(std::time::Duration::from_millis(1000)).await;
		}
	});

	tokio::spawn(async move {
		let mut system = System::new_with_specifics(RefreshKind::nothing().with_processes(ProcessRefreshKind::nothing().without_tasks()));

		loop {
			if !APPLICATION_PLUGINS.read().await.is_empty() {
				system.refresh_processes_specifics(ProcessesToUpdate::All, true, ProcessRefreshKind::nothing().without_tasks());

				// Snapshot the plugins so APPLICATION_PLUGINS is never awaited while APPLICATION_PROCESSES is held.
				// start_monitoring takes them in the opposite order, so doing so here could deadlock.
				let application_plugins = APPLICATION_PLUGINS.read().await.clone();
				for (application, processes) in APPLICATION_PROCESSES.write().await.iter_mut() {
					let mut alive_processes = Vec::with_capacity(processes.len());
					for pid in processes.iter() {
						if system.process(Pid::from_u32(*pid)).is_some() {
							alive_processes.push(*pid);
						} else {
							for plugin in application_plugins.get(application).into_iter().flatten() {
								let _ = crate::events::outbound::applications::application_did_terminate(plugin, application.clone()).await;
							}
						}
					}
					*processes = alive_processes;
				}
			}

			let application_plugins = APPLICATION_PLUGINS.read().await;
			for (application, plugins) in application_plugins.iter() {
				for process in system.processes_by_exact_name(application.as_ref()) {
					let pid = process.pid().as_u32();
					let mut application_processes = APPLICATION_PROCESSES.write().await;
					let pids = application_processes.entry(application.clone()).or_default();
					if !pids.contains(&pid) {
						pids.push(pid);
						for plugin in plugins {
							let _ = crate::events::outbound::applications::application_did_launch(plugin, application.clone()).await;
						}
					}
				}
			}
			drop(application_plugins);

			tokio::time::sleep(std::time::Duration::from_millis(500)).await;
		}
	});
}

pub async fn start_monitoring(plugin: &str, applications: &Vec<String>) {
	let mut application_plugins = APPLICATION_PLUGINS.write().await;

	for application in applications {
		application_plugins.entry(application.to_owned()).or_default().push(plugin.to_owned());

		let application_processes = APPLICATION_PROCESSES.read().await;
		if let Some(pids) = application_processes.get(application) {
			for _ in pids {
				let _ = crate::events::outbound::applications::application_did_launch(plugin, application.to_owned()).await;
			}
		}
	}
}

pub async fn stop_monitoring(plugin: &str) {
	let mut application_plugins = APPLICATION_PLUGINS.write().await;
	for plugins in application_plugins.values_mut() {
		plugins.retain(|p| p != plugin);
	}
	application_plugins.retain(|_, p| !p.is_empty());
}
