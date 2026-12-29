#[path = "support/setup_notifications.rs"]
mod setup_notifications;
mod support;
#[allow(dead_code)] // Shared process fixture; methods it does not use belong to the cucumber binary.
#[path = "cucumber_support/webos.rs"]
mod web_os;

mod auth {
    pub use lg_buddy::auth::SystemUser;
}

mod platform_access_token {
    pub use lg_buddy::platform_access_token::{PlatformAccessToken, PlatformAccessTokenStore};
}

use lg_buddy::commands::{run_screen_off, run_screen_on, run_system_resume};
use lg_buddy::session::runner::{RuntimeActionExecutor, SessionEventDispatcher};
use lg_buddy::session::SessionEvent;
use lg_buddy::settings::SettingsCommand;
use lg_buddy::{run_command, Command};
use std::fs;
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant};
use support::{
    ExecutableScript, MockNmOnline, MockPowerDevil, MockSessionBusIdleMonitor, MockSystemLogind,
    RuntimeStateLayout, TestConfigFile, TestEnv,
};

/// Native webOS config + token for a screen/lifecycle test. The v2 stale gate
/// rejects configs without `tvs_primary_platform`, so every TV-operating
/// entrypoint test must provision a current (native) config. `screen_off`
/// starts the TV with a blanked screen (the screen-on/unblank case).
fn native_config(
    name: &str,
    input: &str,
    screen_off: bool,
) -> (web_os::MockWebOsTv, TestConfigFile) {
    let version = web_os::MockWebOsVersion::WebOs24Version92261;
    let tv = if screen_off {
        web_os::MockWebOsTv::with_version_screen_off(version, input)
    } else {
        web_os::MockWebOsTv::with_version(version, input)
    };
    let config = TestConfigFile::new(name);
    config.write_sample(input);
    config.set_value("tvs_primary_ip", "127.0.0.1");
    config.append_line("tvs_primary_platform=lg_webos");
    let token_dir = config.path().parent().unwrap().join("tvs/primary");
    fs::create_dir_all(&token_dir).unwrap();
    fs::write(
        token_dir.join("access-token.json"),
        r#"{"access_token": "webos-test-access-token"}"#,
    )
    .unwrap();
    (tv, config)
}

#[test]
fn incomplete_install_keeps_the_session_endpoint_reachable_and_cached_reads_do_not_assess() {
    let bus = MockSessionBusIdleMonitor::new("setup-snapshot-bus");
    bus.set_shell_available(true);
    bus.set_screen_saver_available(true);
    bus.set_idle_monitor_available(true);
    let config = TestConfigFile::new("setup-missing-config");
    let mut child = std::process::Command::new(env!("CARGO_BIN_EXE_lg-buddy"))
        .arg("monitor")
        .env("DBUS_SESSION_BUS_ADDRESS", bus.address())
        .env("LG_BUDDY_CONFIG", config.path())
        .env("LG_BUDDY_GNOME_MONITOR_TEST_TIMEOUT_SECS", "60")
        .env_remove("WAYLAND_SOCKET")
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
        .unwrap();
    let connection = dbus::blocking::Connection::new_address(bus.address()).unwrap();
    let proxy = connection.with_proxy(
        "io.github.Staphylococcus.LGBuddy",
        "/io/github/Staphylococcus/LGBuddy/Session",
        Duration::from_millis(200),
    );
    let read = || -> Option<lg_buddy::setup::published::SetupSnapshot> {
        let (json,): (String,) = proxy
            .method_call(
                "io.github.Staphylococcus.LGBuddy.Session1",
                "GetSetupAssessment",
                (),
            )
            .ok()?;
        serde_json::from_str(&json).ok()
    };
    wait_until(Duration::from_secs(3), || {
        read().is_some_and(|snapshot| {
            snapshot.status == lg_buddy::setup::assessment::SetupStatus::Incomplete
        })
    });
    let snapshot = read().unwrap();
    assert!(!snapshot.requirements.is_empty());
    assert!(snapshot.requirements.iter().all(|requirement| {
        requirement.needs_attention
            && requirement.recovery.cause != lg_buddy::setup::recovery::RecoveryCause::Unknown
    }));
    for _ in 0..3 {
        let started = Instant::now();
        assert_eq!(read().unwrap(), snapshot);
        assert!(started.elapsed() < Duration::from_millis(200));
    }
    let (instance, revision): (String, u64) = proxy
        .method_call(
            "io.github.Staphylococcus.LGBuddy.Session1",
            "RequestSetupAssessment",
            (),
        )
        .unwrap();
    assert_eq!(instance, snapshot.instance);
    assert!(revision > snapshot.revision);
    wait_until(Duration::from_secs(3), || {
        read().is_some_and(|snapshot| snapshot.revision >= revision)
    });
    assert!(child.try_wait().unwrap().is_none());
    assert_eq!(bus.user_active_watch_count(), 0);
    assert!(!config.path().exists());
    child.kill().unwrap();
    child.wait().unwrap();
}

#[test]
fn running_monitor_leaves_passive_mode_after_first_pairing_and_honors_declared_policy() {
    use lg_buddy::config::HdmiInput;
    use lg_buddy::pairing::{EnvironmentPairingBackend, PairingBackend, PairingIntent};
    use lg_buddy::tvs::{TvsApplication, TvsIntent};
    use std::os::unix::fs::PermissionsExt;

    struct Monitor(std::process::Child);
    impl Drop for Monitor {
        fn drop(&mut self) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }

    let mut env = TestEnv::new();
    for (enabled, invalid_profile, explicit_path) in [
        (true, false, true),
        (true, false, false),
        (true, true, true),
        (false, false, true),
    ] {
        let bus = MockSessionBusIdleMonitor::new("first-pairing-bus");
        bus.set_shell_available(true);
        bus.set_screen_saver_available(true);
        bus.set_idle_monitor_available(true);
        let logind = MockSystemLogind::new("first-pairing-logind");
        logind.reset();
        let tv = web_os::MockWebOsTv::with_version(
            web_os::MockWebOsVersion::WebOs24Version92261,
            "HDMI_2",
        );
        let config = TestConfigFile::new("first-pairing-config");
        let runtime = RuntimeStateLayout::new("first-pairing-runtime");
        let config_home = config.path().with_file_name("xdg");
        let generation = config.path().with_file_name("generation.json");
        fs::write(
            &generation,
            serde_json::to_vec(&serde_json::json!({
                "version":1, "source":"nix", "settings": {
                    "screen.idle_blank":enabled, "screen.idle_timeout":1
                }
            }))
            .unwrap(),
        )
        .unwrap();
        fs::set_permissions(&generation, fs::Permissions::from_mode(0o444)).unwrap();
        let publication = std::process::Command::new(env!("CARGO_BIN_EXE_lg-buddy"))
            .args(["config-binding", "publish-user"])
            .arg(config.path())
            .arg(&generation)
            .env("XDG_CONFIG_HOME", &config_home)
            .env_remove("SUDO_USER")
            .env_remove("SUDO_UID")
            .output()
            .unwrap();
        assert!(publication.status.success(), "{publication:?}");
        if invalid_profile {
            config.write_contents("tvs_primary_platform=lg_webos\ntvs_primary_ip=invalid\n");
        }
        env.set("LG_BUDDY_CONFIG", config.path());
        env.set("XDG_CONFIG_HOME", &config_home);
        env.remove("SUDO_USER");
        env.remove("SUDO_UID");
        let mut command = std::process::Command::new(env!("CARGO_BIN_EXE_lg-buddy"));
        if !explicit_path {
            command.env_remove("LG_BUDDY_CONFIG");
        }
        let mut monitor = Monitor(
            command
                .arg("monitor")
                .env("LG_BUDDY_SESSION_RUNTIME_DIR", runtime.session_dir())
                .env("DBUS_SESSION_BUS_ADDRESS", bus.address())
                .env("DBUS_SYSTEM_BUS_ADDRESS", logind.address())
                .env("XDG_SESSION_ID", "test-session")
                .env("LG_BUDDY_SCREEN_BACKEND", "auto")
                .env_remove("WAYLAND_DISPLAY")
                .env_remove("WAYLAND_SOCKET")
                .env("LG_BUDDY_GAMEPAD_ACTIVITY_SOURCE", "disabled")
                .env("LG_BUDDY_GNOME_MONITOR_TEST_TIMEOUT_SECS", "60")
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null())
                .spawn()
                .unwrap(),
        );
        let connection = dbus::blocking::Connection::new_address(bus.address()).unwrap();
        let owner = || -> Option<String> {
            let (owner,): (String,) = connection
                .with_proxy(
                    "org.freedesktop.DBus",
                    "/org/freedesktop/DBus",
                    Duration::from_millis(200),
                )
                .method_call(
                    "org.freedesktop.DBus",
                    "GetNameOwner",
                    ("io.github.Staphylococcus.LGBuddy",),
                )
                .ok()?;
            Some(owner)
        };
        wait_until(Duration::from_secs(3), || owner().is_some());
        let original_owner = owner().unwrap();
        let snapshot = || -> Option<lg_buddy::setup::published::SetupSnapshot> {
            let (json,): (String,) = connection
                .with_proxy(
                    &original_owner,
                    "/io/github/Staphylococcus/LGBuddy/Session",
                    Duration::from_millis(200),
                )
                .method_call(
                    "io.github.Staphylococcus.LGBuddy.Session1",
                    "GetSetupAssessment",
                    (),
                )
                .ok()?;
            serde_json::from_str(&json).ok()
        };
        wait_until(Duration::from_secs(3), || snapshot().is_some());
        let original_instance = snapshot().unwrap().instance;
        assert_eq!(config.path().exists(), invalid_profile);
        assert_eq!(bus.user_active_watch_count(), 0);
        assert_eq!(tv.snapshot().connection_count, 0);
        if invalid_profile {
            // Repair the rejected profile before pairing; pairing deliberately
            // refuses to overwrite malformed TV data on its own.
            fs::remove_file(config.path()).unwrap();
        }

        // Drive the production pairing backend, including verification and atomic
        // config/credential publication, while the original monitor stays alive.
        let (mut app, opened) = TvsApplication::open();
        app.complete_read(opened.read_operation().unwrap(), Ok(Vec::new()))
            .unwrap();
        app.handle_intent(TvsIntent::PairTv).unwrap();
        for intent in [
            PairingIntent::SetAddress("127.0.0.1".into()),
            PairingIntent::SetMac("02:11:22:33:44:55".into()),
            PairingIntent::SetInput(HdmiInput::Hdmi2),
        ] {
            app.handle_intent(TvsIntent::Pairing(intent)).unwrap();
        }
        let transition = app
            .handle_intent(TvsIntent::Pairing(PairingIntent::Submit))
            .unwrap();
        let operation = transition.pairing_operation().unwrap();
        let paired = EnvironmentPairingBackend
            .pair(operation, &mut |_| {})
            .unwrap_or_else(|error| {
                panic!("pairing failed (enabled={enabled}, invalid={invalid_profile}, explicit={explicit_path}): {error:?}")
            });
        app.complete_pairing(operation, Ok(paired.into_profile()))
            .unwrap();
        assert_eq!(tv.snapshot().pairing_prompt_count, 1);
        let token = config
            .path()
            .with_file_name("tvs")
            .join("primary/access-token.json");
        let credential = fs::read(&token).unwrap();
        let saved = fs::read(config.path()).unwrap();

        if enabled {
            wait_until(Duration::from_secs(6), || !tv.snapshot().screen_on);
            assert!(bus.user_active_watch_count() > 0);
            runtime.assert_session_marker_exists();
            bus.emit_screen_saver_active();
            wait_until(Duration::from_secs(3), || tv.snapshot().screen_on);
            runtime.assert_session_marker_absent();
        } else {
            let deadline = Instant::now() + Duration::from_secs(2);
            while Instant::now() < deadline {
                assert!(tv.snapshot().screen_on);
                assert_eq!(bus.user_active_watch_count(), 0);
                thread::sleep(Duration::from_millis(100));
            }
            runtime.assert_session_marker_absent();
        }
        assert!(monitor.0.try_wait().unwrap().is_none());
        assert_eq!(owner().as_deref(), Some(original_owner.as_str()));
        assert_eq!(snapshot().unwrap().instance, original_instance);
        assert_eq!(fs::read(config.path()).unwrap(), saved);
        assert_eq!(fs::read(&token).unwrap(), credential);
        assert_eq!(tv.snapshot().pairing_prompt_count, 1);
        tv.assert_healthy();
    }
}

#[test]
fn setup_notification_keeps_reads_fast_and_only_trusted_action_opens_ordinary_gui() {
    use std::os::unix::fs::PermissionsExt;
    let _env = TestEnv::new();
    let bus = MockSessionBusIdleMonitor::new("setup-attention-bus");
    let system = MockSystemLogind::new("setup-attention-logind");
    let config = TestConfigFile::new("setup-attention-config");
    let runtime = RuntimeStateLayout::new("setup-attention-runtime");
    let directory = runtime.session_dir();
    fs::create_dir(&directory).unwrap();
    fs::set_permissions(&directory, fs::Permissions::from_mode(0o700)).unwrap();
    let launched = directory.join("gui-arguments");
    let gui = ExecutableScript::new(
        "setup-attention-gui",
        "lg-buddy-gui",
        &format!(
            "#!/bin/sh\nprintf '%s\\n' \"$#\" \"$XDG_ACTIVATION_TOKEN\" \"$DESKTOP_STARTUP_ID\" >> '{}'\n",
            launched.display()
        ),
    );
    let agent = setup_notifications::NotificationAgent::new(bus.address());
    struct RunningChild(std::process::Child);
    impl Drop for RunningChild {
        fn drop(&mut self) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }
    let start = |config: &std::path::Path| {
        RunningChild(
            std::process::Command::new(env!("CARGO_BIN_EXE_lg-buddy"))
                .arg("monitor")
                .env("DBUS_SESSION_BUS_ADDRESS", bus.address())
                .env("DBUS_SYSTEM_BUS_ADDRESS", system.address())
                .env("LG_BUDDY_CONFIG", config)
                .env("LG_BUDDY_GUI", gui.path())
                .env("XDG_RUNTIME_DIR", &directory)
                .env("XDG_SESSION_ID", "test-session")
                .env("LG_BUDDY_GNOME_MONITOR_TEST_TIMEOUT_SECS", "60")
                .env_remove("WAYLAND_SOCKET")
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null())
                .spawn()
                .unwrap(),
        )
    };
    let child = start(config.path());
    let delivery = agent
        .deliveries
        .recv_timeout(Duration::from_secs(5))
        .unwrap();
    assert_eq!(delivery.summary, "LG Buddy needs attention");
    assert!(!delivery.body.is_empty());
    assert_eq!(
        delivery.actions,
        [
            "default",
            "Complete setup",
            "complete-setup",
            "Complete setup"
        ]
    );
    let connection = dbus::blocking::Connection::new_address(bus.address()).unwrap();
    let proxy = connection.with_proxy(
        "io.github.Staphylococcus.LGBuddy",
        "/io/github/Staphylococcus/LGBuddy/Session",
        Duration::from_millis(200),
    );
    let read = || -> lg_buddy::setup::published::SetupSnapshot {
        let (json,): (String,) = proxy
            .method_call(
                "io.github.Staphylococcus.LGBuddy.Session1",
                "GetSetupAssessment",
                (),
            )
            .unwrap();
        serde_json::from_str(&json).unwrap()
    };
    let snapshot = read();
    assert_eq!(
        snapshot.status,
        lg_buddy::setup::assessment::SetupStatus::Incomplete
    );
    for _ in 0..3 {
        let started = Instant::now();
        assert_eq!(read(), snapshot);
        assert!(started.elapsed() < Duration::from_millis(200));
    }
    agent.release_delivery();
    let ledger = directory.join("lg-buddy-setup-attention.json");
    wait_until(Duration::from_secs(2), || {
        fs::read(&ledger)
            .ok()
            .and_then(|bytes| serde_json::from_slice::<serde_json::Value>(&bytes).ok())
            .is_some_and(|data| data["outstanding"]["id"].as_u64() == Some(delivery.id as u64))
    });
    drop(child);
    let restarted = start(config.path());
    assert_eq!(
        agent.closes.recv_timeout(Duration::from_secs(2)).unwrap(),
        delivery.id
    );
    assert!(agent
        .deliveries
        .recv_timeout(Duration::from_secs(1))
        .is_err());
    agent.invoke(&delivery);
    thread::sleep(Duration::from_millis(300));
    assert!(!launched.exists());
    drop(restarted);

    let new_config = TestConfigFile::new("setup-attention-new-config");
    let child = start(new_config.path());
    let delivery = agent
        .deliveries
        .recv_timeout(Duration::from_secs(5))
        .unwrap();
    let snapshot = read();
    agent.release_delivery();
    // Same path/interface/ID/action, but not the notification service owner.
    setup_notifications::send_token(
        &connection,
        &delivery.sender,
        delivery.id,
        "untrusted-token",
    );
    setup_notifications::send_action(&connection, &delivery.sender, delivery.id, "default");
    thread::sleep(Duration::from_millis(400));
    assert!(!launched.exists());
    let expected = "0\ntrusted-token\ntrusted-token\n";
    agent.invoke_default_with_token(&delivery, "trusted-token");
    wait_until(Duration::from_secs(3), || {
        fs::read_to_string(&launched).ok().as_deref() == Some(expected)
    });
    assert_eq!(fs::read_to_string(&launched).unwrap(), expected);
    assert_eq!(
        agent.closes.recv_timeout(Duration::from_secs(2)).unwrap(),
        delivery.id
    );
    agent.invoke(&delivery);
    thread::sleep(Duration::from_millis(300));
    assert_eq!(fs::read_to_string(&launched).unwrap(), expected);
    assert_eq!(read(), snapshot);
    assert!(!config.path().exists());
    assert!(!new_config.path().exists());
    drop(child);
    let mut restarted = start(new_config.path());
    assert!(agent
        .deliveries
        .recv_timeout(Duration::from_secs(2))
        .is_err());
    assert!(restarted.0.try_wait().unwrap().is_none());
    assert!(!config.path().exists());
}

#[test]
fn session_discovery_does_not_publish_unlock_before_observer_baseline() {
    let _env = TestEnv::new();
    let system = MockSystemLogind::new("setup-attention-discovery");
    system.reset();
    system.set_locked_hint(true);
    system.queue_locked_hint_signal(false);
    let mut bus =
        lg_buddy::session_bus::DbusSessionBusClient::new_address(system.address()).unwrap();
    for _ in 0..2 {
        lg_buddy::sources::linux::logind::resolve_current_graphical_session(
            &mut bus,
            Some("test-session"),
            unsafe { libc::geteuid() },
        )
        .unwrap();
    }
    let connection = dbus::blocking::Connection::new_address(system.address()).unwrap();
    let proxy = connection.with_proxy(
        "org.freedesktop.login1",
        "/org/freedesktop/login1/session/_test_session",
        Duration::from_secs(1),
    );
    let (locked,): (dbus::arg::Variant<bool>,) = proxy
        .method_call(
            "org.freedesktop.DBus.Properties",
            "Get",
            ("org.freedesktop.login1.Session", "LockedHint"),
        )
        .unwrap();
    assert!(
        locked.0,
        "session discovery must not release the queued unlock"
    );
}

#[test]
fn running_monitor_reports_activity_and_the_same_inhibition_evaluation_without_new_checks() {
    let mut env = TestEnv::new();
    let bus = MockSessionBusIdleMonitor::new("monitor-diagnostics-bus");
    bus.set_shell_available(true);
    bus.set_screen_saver_available(true);
    bus.set_idle_monitor_available(true);
    bus.set_idle_inhibitor_count(0);
    let powerdevil = MockPowerDevil::new(bus.address());
    powerdevil.set_inhibited(true);
    powerdevil.delay_next_query(Duration::from_millis(600));
    let logind = MockSystemLogind::new("monitor-diagnostics-logind");
    logind.reset();
    let config = TestConfigFile::new("monitor-diagnostics-config");
    config.write_sample("HDMI_2");
    let original = format!(
        "{}\ntvs_primary_platform=lg_webos\nscreen_honor_idle_inhibitors=enabled\n",
        fs::read_to_string(config.path()).unwrap()
    );
    fs::write(config.path(), &original).unwrap();
    let runtime = RuntimeStateLayout::new("monitor-diagnostics-runtime");
    let state = config.path().with_extension("diagnostic-state");
    let setup_log = state.join("lg-buddy/kwin/setup.log");
    fs::create_dir_all(setup_log.parent().unwrap()).unwrap();
    let setup_history =
        "This is setup history\nCMake: KWin headers unavailable\ntoken=private-setup-value\n";
    fs::write(&setup_log, setup_history).unwrap();
    env.set("XDG_STATE_HOME", &state);
    env.set("DBUS_SESSION_BUS_ADDRESS", bus.address());
    env.set("LG_BUDDY_CONFIG", config.path());
    let mut child = std::process::Command::new(env!("CARGO_BIN_EXE_lg-buddy"))
        .arg("monitor")
        .env("LG_BUDDY_SESSION_RUNTIME_DIR", runtime.session_dir())
        .env("DBUS_SYSTEM_BUS_ADDRESS", logind.address())
        .env("XDG_SESSION_TYPE", "tty")
        .env("LG_BUDDY_SCREEN_BACKEND", "auto")
        .env_remove("WAYLAND_DISPLAY")
        .env_remove("WAYLAND_SOCKET")
        .env("LG_BUDDY_IDLE_TIMEOUT", "1")
        .env("LG_BUDDY_GAMEPAD_ACTIVITY_SOURCE", "disabled")
        // Full diagnostics include several separately bounded host probes.
        // Keep the monitor alive through those probes, then stop it explicitly.
        .env("LG_BUDDY_GNOME_MONITOR_TEST_TIMEOUT_SECS", "60")
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    let connection = dbus::blocking::Connection::new_address(bus.address()).unwrap();
    let read = || -> Option<(String, String, String)> {
        connection
            .with_proxy(
                "io.github.Staphylococcus.LGBuddy",
                "/io/github/Staphylococcus/LGBuddy/Session",
                Duration::from_millis(150),
            )
            .method_call(
                "io.github.Staphylococcus.LGBuddy.Session1",
                "GetMonitorDiagnostics",
                (),
            )
            .ok()
    };
    wait_until(Duration::from_secs(3), || {
        read().is_some_and(|(_, inhibition, _)| inhibition.contains("pull work pending: true"))
    });
    wait_until(Duration::from_secs(2), || {
        read().is_some_and(|(_, inhibition, _)| {
            inhibition.contains("source: powerdevil; result: inhibited")
        })
    });
    let checks = powerdevil.query_count();
    for _ in 0..3 {
        let (activity, inhibition, context) = read().unwrap();
        assert!(
            activity.contains("source: gnome; available: true"),
            "{activity}"
        );
        assert!(activity.contains("source: wayland; available: false"));
        assert!(context.contains("configured integration: auto"));
        assert!(!context.contains("legacy override:"));
        assert!(
            inhibition.contains("source: kwin; result: absent"),
            "{inhibition}"
        );
        assert!(inhibition.contains("aggregate can_blank: false"));
        assert!(inhibition.contains("evaluation age:"));
    }
    // Between bounded retries, completed source evidence remains readable as
    // history, separately from the current gate's lack of fresh permission.
    thread::sleep(Duration::from_millis(150));
    let (_, history, _) = read().unwrap();
    assert!(history.contains("Latest completed evaluation"), "{history}");
    assert!(
        history.contains("source: powerdevil; result: inhibited"),
        "{history}"
    );
    assert!(
        history.contains("current gate can_blank: false"),
        "{history}"
    );
    assert_eq!(
        powerdevil.query_count(),
        checks,
        "reading diagnostics must not query or authorize inhibition"
    );
    bus.schedule_user_activity(Duration::ZERO);
    wait_until(Duration::from_secs(2), || {
        read()
            .is_some_and(|(_, inhibition, _)| inhibition.contains("No active blanking evaluation"))
    });
    // libdbus caches its session address process-wide; earlier integration
    // tests use different private buses. Collect in a fresh application process.
    let report = std::process::Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            "monitor_diagnostics_collector_child",
            "--nocapture",
        ])
        .env("LG_BUDDY_TEST_MONITOR_DIAGNOSTICS_CHILD", "1")
        .output()
        .unwrap();
    assert!(report.status.success(), "{report:?}");
    assert!(child.try_wait().unwrap().is_none());
    child.kill().unwrap();
    child.wait().unwrap();
    assert_eq!(fs::read_to_string(config.path()).unwrap(), original);
    assert_eq!(fs::read_to_string(setup_log).unwrap(), setup_history);
    fs::remove_dir_all(state).unwrap();
}

#[test]
fn monitor_diagnostics_collector_child() {
    if std::env::var_os("LG_BUDDY_TEST_MONITOR_DIAGNOSTICS_CHILD").is_none() {
        return;
    }
    let report = lg_buddy::diagnostics::EnvironmentDiagnosticsCollector.collect();
    assert!(
        report.text().contains("PowerDevil: available; inhibiting"),
        "{}",
        report.text()
    );
    assert!(report.text().contains("KWin: absent"), "{}", report.text());
    assert!(!report.text().contains("No active blanking evaluation"));
    assert!(!report.text().contains("private-setup-value"));

    assert_eq!(
        report
            .sections()
            .iter()
            .map(|section| section.title())
            .collect::<Vec<_>>(),
        [
            "Desktop",
            "Desktop monitor",
            "Activity sources",
            "Inhibition sources",
            "Effective settings",
            "Services",
            "TV observation",
            "Application and build",
            "KWin compositor",
            "KWin setup (historical)",
            "User services (current boot, latest 40 entries)",
            "System services (current boot, latest 40 entries)",
        ]
    );
    let (snapshot, logs) = report.text().split_once("Recent logs").unwrap();
    assert!(snapshot.contains("Current snapshot"));
    assert!(snapshot.contains("PowerDevil: available; inhibiting"));
    assert!(!snapshot.contains("current boot, latest 40 entries"));
    assert!(snapshot.contains("Plasma integration is not applicable"));
    assert!(!snapshot.contains("This is setup history"));
    assert!(logs.contains("This is setup history"));
    assert!(logs.contains("CMake: KWin headers unavailable"));
    assert!(logs.contains("Modified at:"));
    assert!(logs.contains("User services (current boot, latest 40 entries)"));
    assert!(
        report.text().contains("source: gnome; available: true"),
        "{}",
        report.text()
    );
}

#[test]
fn restarted_monitor_uses_declared_idle_blanking_in_both_directions() {
    let _env = TestEnv::new();
    for enabled in [true, false] {
        let bus = MockSessionBusIdleMonitor::new("declarative-monitor-bus");
        bus.set_shell_available(true);
        bus.set_screen_saver_available(true);
        bus.set_idle_monitor_available(true);
        let logind = MockSystemLogind::new("declarative-monitor-logind");
        logind.reset();
        let (tv, config) = native_config("declarative-monitor-config", "HDMI_2", false);
        config.append_line(if enabled {
            "screen_idle_blank=disabled"
        } else {
            "screen_idle_blank=enabled"
        });
        let original = fs::read(config.path()).unwrap();
        let token = config
            .path()
            .parent()
            .unwrap()
            .join("tvs/primary/access-token.json");
        let credential = fs::read(&token).unwrap();
        let generation = config.path().with_file_name("generation.json");
        fs::write(
            &generation,
            serde_json::to_vec(&serde_json::json!({
                "version":1, "source":"nix", "settings": {
                    "screen.idle_blank":enabled, "screen.idle_timeout":1
                }
            }))
            .unwrap(),
        )
        .unwrap();
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&generation, fs::Permissions::from_mode(0o444)).unwrap();
        let config_home = config.path().parent().unwrap().join("xdg");
        let publication = std::process::Command::new(env!("CARGO_BIN_EXE_lg-buddy"))
            .args(["config-binding", "publish-user"])
            .arg(config.path())
            .arg(&generation)
            .env("XDG_CONFIG_HOME", &config_home)
            .env_remove("SUDO_USER")
            .env_remove("SUDO_UID")
            .output()
            .unwrap();
        assert!(publication.status.success(), "{publication:?}");
        let runtime = RuntimeStateLayout::new("declarative-monitor-runtime");
        let output = std::process::Command::new(env!("CARGO_BIN_EXE_lg-buddy"))
            .arg("monitor")
            .env_remove("LG_BUDDY_CONFIG")
            .env("XDG_CONFIG_HOME", &config_home)
            .env_remove("SUDO_USER")
            .env_remove("SUDO_UID")
            .env("LG_BUDDY_SESSION_RUNTIME_DIR", runtime.session_dir())
            .env("DBUS_SESSION_BUS_ADDRESS", bus.address())
            .env("DBUS_SYSTEM_BUS_ADDRESS", logind.address())
            .env("XDG_SESSION_ID", "test-session")
            .env("LG_BUDDY_SCREEN_BACKEND", "gnome")
            .env_remove("WAYLAND_DISPLAY")
            .env_remove("WAYLAND_SOCKET")
            .env("LG_BUDDY_GAMEPAD_ACTIVITY_SOURCE", "disabled")
            .env("LG_BUDDY_GNOME_MONITOR_TEST_TIMEOUT_SECS", "2.5")
            .output()
            .unwrap();
        assert!(output.status.success(), "{output:?}");
        assert_eq!(bus.user_active_watch_count() > 0, enabled);
        assert_eq!(tv.snapshot().screen_on, !enabled);
        if !enabled {
            assert_eq!(tv.snapshot().connection_count, 0);
            runtime.assert_session_marker_absent();
        }
        assert_eq!(fs::read(config.path()).unwrap(), original);
        assert_eq!(fs::read(&token).unwrap(), credential);
    }
}

#[test]
fn monitor_discards_a_pre_suspend_inhibition_answer_after_resume() {
    let _env = TestEnv::new();
    let bus = MockSessionBusIdleMonitor::new("monitor-inhibition-resume-bus");
    bus.set_shell_available(true);
    bus.set_screen_saver_available(true);
    bus.set_idle_monitor_available(true);
    bus.set_idle_inhibitor_count(0);
    let powerdevil = MockPowerDevil::new(bus.address());
    powerdevil.delay_next_query(Duration::from_millis(600));
    let logind = MockSystemLogind::new("monitor-inhibition-resume-logind");
    logind.reset();
    let tv =
        web_os::MockWebOsTv::with_version(web_os::MockWebOsVersion::WebOs24Version92261, "HDMI_2");
    let config = TestConfigFile::new("monitor-inhibition-resume-config");
    config.write_sample("HDMI_2");
    config.set_value("tvs_primary_ip", "127.0.0.1");
    let contents = fs::read_to_string(config.path()).unwrap();
    fs::write(
        config.path(),
        format!(
            "{contents}\ntvs_primary_platform=lg_webos\nscreen_honor_idle_inhibitors=enabled\n"
        ),
    )
    .unwrap();
    let token_dir = config.path().parent().unwrap().join("tvs/primary");
    fs::create_dir_all(&token_dir).unwrap();
    fs::write(
        token_dir.join("access-token.json"),
        r#"{"access_token": "webos-test-access-token"}"#,
    )
    .unwrap();
    let runtime = RuntimeStateLayout::new("monitor-inhibition-resume-runtime");
    let child = std::process::Command::new(env!("CARGO_BIN_EXE_lg-buddy"))
        .arg("monitor")
        .env("LG_BUDDY_CONFIG", config.path())
        .env("LG_BUDDY_SESSION_RUNTIME_DIR", runtime.session_dir())
        .env("DBUS_SESSION_BUS_ADDRESS", bus.address())
        .env("DBUS_SYSTEM_BUS_ADDRESS", logind.address())
        .env("XDG_SESSION_ID", "test-session")
        .env("LG_BUDDY_SCREEN_BACKEND", "gnome")
        .env("LG_BUDDY_IDLE_TIMEOUT", "1")
        .env("LG_BUDDY_GAMEPAD_ACTIVITY_SOURCE", "disabled")
        .env("LG_BUDDY_GNOME_MONITOR_TEST_TIMEOUT_SECS", "2.8")
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    wait_until(Duration::from_secs(2), || powerdevil.query_count() > 0);
    // The old query captured clear. Playback starts across a lifecycle change;
    // the completed old reply must not authorize a post-resume blank.
    powerdevil.set_inhibited(true);
    logind.queue_prepare_for_sleep_signal(true);
    logind.queue_prepare_for_sleep_signal(false);
    let output = child.wait_with_output().unwrap();
    assert!(output.status.success(), "{output:?}");
    assert!(
        powerdevil.query_count() >= 2,
        "resume must trigger a fresh query"
    );
    let uris = tv.snapshot().request_uris;
    assert!(
        uris.is_empty(),
        "invalidation must not dispatch any TV operation: {uris:?}"
    );
    runtime.assert_session_marker_absent();
}

#[test]
fn monitor_readiness_probe_removes_only_valid_watches_on_success_and_partial_setup() {
    // Use the fixture's private daemon. Own the service names here so each
    // method reply, including the zero ID, comes from the same unique sender.
    let bus = MockSessionBusIdleMonitor::new("monitor-readiness");
    let service = dbus::blocking::Connection::new_address(bus.address()).unwrap();
    for name in [
        "org.gnome.Shell",
        "org.gnome.ScreenSaver",
        "org.gnome.Mutter.IdleMonitor",
    ] {
        service.request_name(name, false, false, true).unwrap();
    }
    let next = |member: &str| loop {
        let call = service
            .channel()
            .blocking_pop_message(Duration::from_secs(5))
            .unwrap()
            .expect("expected probe call");
        if call.msg_type() == dbus::MessageType::MethodCall {
            assert_eq!(call.member().unwrap().to_string(), member);
            assert_eq!(
                call.destination().unwrap().to_string(),
                service.unique_name().to_string()
            );
            break call;
        }
    };
    let reply = |message| {
        service.channel().send(message).unwrap();
        service.channel().flush();
    };

    for (input_id, expected, exit) in [(0u32, &[7u32][..], 3), (8, &[7, 8][..], 0)] {
        let mut probe = std::process::Command::new(env!("CARGO_BIN_EXE_lg-buddy"))
            .args(["gnome-readiness-probe", "--bus", bus.address()])
            .stderr(std::process::Stdio::piped())
            .spawn()
            .unwrap();
        let idle = next("AddIdleWatch");
        assert_eq!(
            idle.read1::<u64>().unwrap(),
            lg_buddy::config::DEFAULT_IDLE_TIMEOUT * 1000
        );
        reply(idle.method_return().append1(7u32));
        reply(next("AddUserActiveWatch").method_return().append1(input_id));
        if input_id != 0 {
            reply(next("GetActive").method_return().append1(false));
            reply(next("GetIdletime").method_return().append1(42u64));
        }
        let mut removed = Vec::new();
        for _ in expected {
            let remove = next("RemoveWatch");
            removed.push(remove.read1::<u32>().unwrap());
            reply(remove.method_return());
        }
        removed.sort_unstable();
        assert_eq!(removed, expected);
        assert_eq!(probe.wait().unwrap().code(), Some(exit));
    }
}

#[test]
fn monitor_recovers_gnome_activity_after_the_service_disappears() {
    let _env = TestEnv::new();
    let bus = MockSessionBusIdleMonitor::new("entrypoint-gnome-recovery-bus");
    bus.set_shell_available(true);
    bus.set_screen_saver_available(true);
    bus.set_idle_monitor_available(true);
    let logind = MockSystemLogind::new("entrypoint-gnome-recovery-logind");
    logind.reset();
    let tv = web_os::MockWebOsTv::with_version_screen_off(
        web_os::MockWebOsVersion::WebOs24Version92261,
        "HDMI_2",
    );
    let config = TestConfigFile::new("entrypoint-gnome-recovery-config");
    config.write_sample("HDMI_2");
    config.set_value("tvs_primary_ip", "127.0.0.1");
    config.append_line("tvs_primary_platform=lg_webos");
    let token_dir = config.path().parent().unwrap().join("tvs/primary");
    fs::create_dir_all(&token_dir).unwrap();
    fs::write(
        token_dir.join("access-token.json"),
        r#"{"access_token": "webos-test-access-token"}"#,
    )
    .unwrap();
    let runtime = RuntimeStateLayout::new("entrypoint-gnome-recovery-runtime");
    runtime.create_session_marker();
    let log_path = config.path().with_file_name("monitor.log");
    let child = std::process::Command::new(env!("CARGO_BIN_EXE_lg-buddy"))
        .arg("monitor")
        .env("LG_BUDDY_CONFIG", config.path())
        .env("LG_BUDDY_SESSION_RUNTIME_DIR", runtime.session_dir())
        .env("DBUS_SESSION_BUS_ADDRESS", bus.address())
        .env("DBUS_SYSTEM_BUS_ADDRESS", logind.address())
        .env("LG_BUDDY_SCREEN_BACKEND", "gnome")
        .env("LG_BUDDY_GAMEPAD_ACTIVITY_SOURCE", "disabled")
        .env("LG_BUDDY_GNOME_MONITOR_TEST_TIMEOUT_SECS", "8")
        .stdout(fs::File::create(&log_path).unwrap())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    let output = || fs::read_to_string(&log_path).unwrap();
    wait_until(Duration::from_secs(3), || {
        output().contains("source=gnome available=true")
    });
    bus.set_idle_monitor_available(false);
    wait_until(Duration::from_secs(2), || {
        output().contains("Mutter IdleMonitor owner changed")
    });
    bus.set_idle_monitor_available(true);
    wait_until(Duration::from_secs(4), || {
        output().matches("source=gnome available=true").count() == 2
    });
    bus.schedule_user_activity(Duration::ZERO);
    wait_until(Duration::from_secs(2), || {
        tv.snapshot()
            .request_uris
            .iter()
            .any(|uri| uri.as_str() == "ssap://com.webos.service.tvpower/power/turnOnScreen")
    });
    let result = child.wait_with_output().unwrap();
    assert!(result.status.success(), "{result:?}\n{}", output());
    assert_eq!(output().matches("Using GNOME backend").count(), 1);
    let uris = tv.snapshot().request_uris;
    assert_eq!(
        uris.iter()
            .filter(|uri| { uri.as_str() == "ssap://com.webos.service.tvpower/power/turnOnScreen" })
            .count(),
        1,
        "recovery must unblank exactly once: {uris:?}"
    );
    runtime.assert_session_marker_absent();
}

#[test]
fn desktop_entry_opens_the_application_through_the_stable_launcher() {
    let desktop_entry = fs::read_to_string(
        std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../..")
            .join("io.github.staphylococcus.LGBuddy.desktop"),
    )
    .expect("read application desktop entry");
    let lines = desktop_entry.lines().collect::<Vec<_>>();

    assert!(lines.contains(&"Name=LG Buddy"));
    assert!(lines.contains(&"Icon=io.github.staphylococcus.LGBuddy"));
    assert!(lines.contains(&"Exec=/usr/bin/lg-buddy"));
    assert!(lines.contains(&"Terminal=false"));
    assert!(!lines
        .iter()
        .any(|line| line.starts_with("Exec=") && line.contains("lg-buddy-gui")));
}

#[test]
fn graphical_entrypoints_forward_the_destination_before_loading_tv_configuration() {
    let gui = ExecutableScript::new(
        "entrypoint-gui",
        "lg-buddy-gui",
        "#!/bin/sh\nprintf '%s' \"$*\" > \"$LG_BUDDY_TEST_GUI_CALLS\"\n",
    );
    let calls = gui.path().with_file_name("calls");
    let config = TestConfigFile::new("entrypoint-gui-no-config");
    for (arguments, expected) in [(&[][..], ""), (&["brightness"][..], "brightness")] {
        let output = std::process::Command::new(env!("CARGO_BIN_EXE_lg-buddy"))
            .args(arguments)
            .env("LG_BUDDY_GUI", gui.path())
            .env("LG_BUDDY_CONFIG", config.path())
            .env("LG_BUDDY_TEST_GUI_CALLS", &calls)
            .output()
            .expect("launch application");
        assert!(output.status.success(), "{output:?}");
        assert_eq!(fs::read_to_string(&calls).unwrap(), expected);
        fs::remove_file(&calls).unwrap();
    }
    assert!(
        !config.path().exists(),
        "opening the GUI must not create TV configuration"
    );
}

#[test]
fn normal_launch_requires_the_gui_while_explicit_help_stays_headless() {
    let config = TestConfigFile::new("entrypoint-missing-gui");
    let invoke = |arguments: &[&str]| {
        std::process::Command::new(env!("CARGO_BIN_EXE_lg-buddy"))
            .args(arguments)
            .env("LG_BUDDY_GUI", config.path().with_file_name("missing-gui"))
            .env("LG_BUDDY_CONFIG", config.path())
            .output()
            .expect("invoke application")
    };
    let missing = invoke(&[]);
    assert_eq!(missing.status.code(), Some(1));
    assert!(String::from_utf8_lossy(&missing.stderr).contains("LG Buddy GUI is not installed"));
    let help = invoke(&["--help"]);
    let explicit_help = invoke(&["help"]);
    assert!(help.status.success());
    assert!(explicit_help.status.success());
    assert_eq!(help.stdout, explicit_help.stdout);
    assert!(String::from_utf8_lossy(&help.stdout).contains("brightness get"));
}

#[test]
fn run_screen_off_loads_config_and_uses_session_runtime_override() {
    let mut env = TestEnv::new();
    let (tv, config) = native_config("entrypoint-screen-off-config", "HDMI_2", false);

    let runtime = RuntimeStateLayout::new("entrypoint-screen-off-runtime");
    env.set("LG_BUDDY_CONFIG", config.path());
    env.set("LG_BUDDY_SESSION_RUNTIME_DIR", runtime.session_dir());

    let mut output = Vec::new();
    run_screen_off(&mut output).expect("screen-off should succeed");

    runtime.assert_session_marker_exists();
    assert_eq!(
        tv.snapshot().request_uris,
        vec![
            "ssap://com.webos.applicationManager/getForegroundAppInfo",
            "ssap://com.webos.service.tvpower/power/turnOffScreen",
            "ssap://com.webos.service.tvpower/power/getPowerState",
        ]
    );
    assert!(!tv.snapshot().screen_on);
    assert!(String::from_utf8(output)
        .expect("utf8 output")
        .contains("Screen blank command succeeded."));
}

#[test]
fn run_screen_off_falls_back_after_one_failed_reconnect() {
    let mut env = TestEnv::new();
    let (tv, config) = native_config("entrypoint-screen-off-reconnect-config", "HDMI_2", false);
    tv.interrupt_next_handshakes(2);
    let runtime = RuntimeStateLayout::new("entrypoint-screen-off-reconnect-runtime");
    env.set("LG_BUDDY_CONFIG", config.path());
    env.set("LG_BUDDY_SESSION_RUNTIME_DIR", runtime.session_dir());

    let mut output = Vec::new();
    run_screen_off(&mut output).expect("screen-off should fall back to power-off");

    runtime.assert_session_marker_exists();
    let snapshot = tv.snapshot();
    assert_eq!(
        snapshot.request_uris,
        vec![
            "ssap://com.webos.service.tvpower/power/getPowerState",
            "ssap://system/turnOff",
        ]
    );
    assert_eq!(snapshot.power_off_count, 1);
    assert!(String::from_utf8(output)
        .expect("utf8 output")
        .contains("Fallback power_off succeeded."));
}

#[test]
fn run_screen_on_loads_config_and_clears_session_marker() {
    let mut env = TestEnv::new();
    let (tv, config) = native_config("entrypoint-screen-on-config", "HDMI_3", true);

    let runtime = RuntimeStateLayout::new("entrypoint-screen-on-runtime");
    runtime.create_session_marker();

    env.set("LG_BUDDY_CONFIG", config.path());
    env.set("LG_BUDDY_SESSION_RUNTIME_DIR", runtime.session_dir());

    let mut output = Vec::new();
    run_screen_on(&mut output).expect("screen-on should succeed");

    runtime.assert_session_marker_absent();
    assert_eq!(
        tv.snapshot().request_uris,
        vec![
            "ssap://com.webos.service.tvpower/power/turnOnScreen",
            "ssap://com.webos.service.tvpower/power/getPowerState",
        ]
    );
    assert!(tv.snapshot().screen_on);
    assert!(String::from_utf8(output)
        .expect("utf8 output")
        .contains("Screen unblank succeeded."));
}

#[test]
fn run_screen_on_loads_aggressive_config_and_restores_without_session_marker() {
    let mut env = TestEnv::new();
    let (tv, config) = native_config("entrypoint-screen-on-aggressive-config", "HDMI_3", true);
    config.append_line("screen_restore_policy=aggressive");

    let runtime = RuntimeStateLayout::new("entrypoint-screen-on-aggressive-runtime");

    env.set("LG_BUDDY_CONFIG", config.path());
    env.set("LG_BUDDY_SESSION_RUNTIME_DIR", runtime.session_dir());

    let mut output = Vec::new();
    run_screen_on(&mut output).expect("screen-on should restore in aggressive mode");

    runtime.assert_session_marker_absent();
    assert_eq!(
        tv.snapshot().request_uris,
        vec![
            "ssap://com.webos.service.tvpower/power/turnOnScreen",
            "ssap://com.webos.service.tvpower/power/getPowerState",
        ]
    );
    assert!(tv.snapshot().screen_on);
    let output = String::from_utf8(output).expect("utf8 output");
    assert!(output.contains("Aggressive restore policy is enabled"));
    assert!(output.contains("Screen unblank succeeded."));
}

#[test]
fn settings_set_restore_policy_is_loaded_by_screen_runtime() {
    let mut env = TestEnv::new();
    let (tv, config) = native_config("entrypoint-settings-set-runtime-config", "HDMI_3", true);
    let runtime = RuntimeStateLayout::new("entrypoint-settings-set-runtime-state");

    env.set("LG_BUDDY_CONFIG", config.path());
    env.set("LG_BUDDY_SESSION_RUNTIME_DIR", runtime.session_dir());
    env.set("LG_BUDDY_SKIP_SYSTEMD_ACTIONS", "1");

    let mut settings_output = Vec::new();
    run_command(
        Command::Settings(SettingsCommand::Set {
            key: "screen.restore_policy".to_string(),
            value: "aggressive".to_string(),
        }),
        &mut settings_output,
    )
    .expect("settings set should succeed");

    assert!(fs::read_to_string(config.path())
        .expect("read config")
        .contains("screen_restore_policy=aggressive\n"));
    assert!(String::from_utf8(settings_output)
        .expect("settings output utf8")
        .contains("apply: skipped systemd apply"));

    let mut output = Vec::new();
    run_screen_on(&mut output).expect("screen-on should use settings-written policy");

    runtime.assert_session_marker_absent();
    assert_eq!(
        tv.snapshot().request_uris,
        vec![
            "ssap://com.webos.service.tvpower/power/turnOnScreen",
            "ssap://com.webos.service.tvpower/power/getPowerState",
        ]
    );
    assert!(tv.snapshot().screen_on);
    assert!(String::from_utf8(output)
        .expect("screen output utf8")
        .contains("Aggressive restore policy is enabled"));
}

#[test]
fn settings_unset_restore_policy_is_loaded_as_screen_runtime_default() {
    let mut env = TestEnv::new();
    let (tv, config) = native_config("entrypoint-settings-unset-runtime-config", "HDMI_3", true);
    config.append_line("screen_restore_policy=aggressive");
    let runtime = RuntimeStateLayout::new("entrypoint-settings-unset-runtime-state");

    env.set("LG_BUDDY_CONFIG", config.path());
    env.set("LG_BUDDY_SESSION_RUNTIME_DIR", runtime.session_dir());
    env.set("LG_BUDDY_SKIP_SYSTEMD_ACTIONS", "1");

    let mut settings_output = Vec::new();
    run_command(
        Command::Settings(SettingsCommand::Unset("screen.restore_policy".to_string())),
        &mut settings_output,
    )
    .expect("settings unset should succeed");

    assert!(!fs::read_to_string(config.path())
        .expect("read config")
        .contains("screen_restore_policy="));
    assert!(String::from_utf8(settings_output)
        .expect("settings output utf8")
        .contains("screen.restore_policy unset"));

    let mut output = Vec::new();
    run_screen_on(&mut output).expect("screen-on should use default conservative policy");

    runtime.assert_session_marker_absent();
    assert!(tv.snapshot().request_uris.is_empty());
    assert!(String::from_utf8(output)
        .expect("screen output utf8")
        .contains("State file not found"));
}

#[test]
fn settings_set_screen_key_restarts_active_user_screen_service() {
    let config = TestConfigFile::new("entrypoint-settings-apply-config");
    config.write_sample("HDMI_3");
    let systemctl_log = config.path().with_file_name("systemctl.log");
    let systemctl = ExecutableScript::new(
        "entrypoint-settings-apply-systemctl",
        "systemctl",
        &format!(
            "#!/bin/sh\n\
printf '%s\\n' \"$*\" >> '{}'\n\
case \"$2\" in\n\
  cat|is-active|is-enabled|restart) exit 0 ;;\n\
  *) exit 1 ;;\n\
esac\n",
            systemctl_log.display()
        ),
    );

    let mut env = TestEnv::new();
    env.set("LG_BUDDY_CONFIG", config.path());
    env.set("LG_BUDDY_SYSTEMCTL", systemctl.path());
    env.remove("LG_BUDDY_SKIP_SYSTEMD_ACTIONS");

    let mut output = Vec::new();
    run_command(
        Command::Settings(SettingsCommand::Set {
            key: "screen.idle_timeout".to_string(),
            value: "600".to_string(),
        }),
        &mut output,
    )
    .expect("settings set should restart active user service");

    assert!(fs::read_to_string(config.path())
        .expect("read config")
        .contains("screen_idle_timeout=600\n"));
    assert!(String::from_utf8(output)
        .expect("settings output utf8")
        .contains("apply: restarted LG_Buddy_screen.service"));

    let systemctl_calls = fs::read_to_string(systemctl_log).expect("read systemctl log");
    assert!(systemctl_calls.contains("--user cat LG_Buddy_screen.service"));
    assert!(systemctl_calls.contains("--user is-active --quiet LG_Buddy_screen.service"));
    assert!(systemctl_calls.contains("--user restart LG_Buddy_screen.service"));
}

#[test]
fn settings_set_lifecycle_policy_updates_config_without_systemd_apply() {
    let config = TestConfigFile::new("entrypoint-settings-lifecycle-policy-config");
    config.write_sample("HDMI_3");

    let mut env = TestEnv::new();
    env.set("LG_BUDDY_CONFIG", config.path());

    let mut output = Vec::new();
    run_command(
        Command::Settings(SettingsCommand::Set {
            key: "system.sleep_wake_policy".to_string(),
            value: "disabled".to_string(),
        }),
        &mut output,
    )
    .expect("lifecycle policy should be writable");

    assert!(fs::read_to_string(config.path())
        .expect("read config")
        .contains("system_sleep_wake_policy=disabled\n"));
    let output = String::from_utf8(output).expect("settings output utf8");
    assert!(output.contains("system.sleep_wake_policy=disabled"));
    assert!(output.contains("apply: no runtime apply action required"));
}

#[test]
fn run_system_resume_clears_sleep_cycle_state_and_preserves_session_marker() {
    let mut env = TestEnv::new();
    let (tv, config) = native_config("entrypoint-system-resume-config", "HDMI_2", false);
    config.set_value("tvs_primary_input", "HDMI_3");
    let nm_online = MockNmOnline::new("entrypoint-system-resume-nm-online");
    let nm_online_wrapper = nm_online.command_wrapper("entrypoint-system-resume-nm-online-wrapper");

    let runtime = RuntimeStateLayout::new("entrypoint-system-resume-runtime");
    runtime.create_session_marker();
    runtime.create_system_marker();
    let attempt_marker = runtime.system_dir().join("system_sleep_attempted");
    let cycle_state = runtime.system_dir().join("system_sleep_cycle");
    fs::write(&attempt_marker, "").expect("create attempt marker");
    fs::write(&cycle_state, "outcome=completed\n").expect("create cycle state");

    env.set("LG_BUDDY_CONFIG", config.path());
    env.set("LG_BUDDY_SYSTEM_RUNTIME_DIR", runtime.system_dir());
    env.set("LG_BUDDY_NM_ONLINE", nm_online_wrapper.path());
    env.set("LG_BUDDY_STARTUP_INITIAL_WAKE_DELAY_SECS", "0");
    env.set("LG_BUDDY_TV_ROUTE_WAIT_ATTEMPTS", "1");
    env.set("LG_BUDDY_TV_ROUTE_WAIT_DELAY_MS", "0");

    let mut output = Vec::new();
    run_system_resume(&mut output).expect("system resume should succeed");

    runtime.assert_system_marker_absent();
    runtime.assert_session_marker_exists();
    assert!(!attempt_marker.exists());
    assert!(!cycle_state.exists());
    let snapshot = tv.snapshot();
    assert_eq!(snapshot.input, "HDMI_3");
    assert_eq!(
        snapshot.request_uris,
        vec![
            "ssap://tv/switchInput",
            "ssap://com.webos.service.tvpower/power/getPowerState",
            "ssap://com.webos.applicationManager/getForegroundAppInfo",
        ]
    );
    assert_eq!(nm_online.invocations().len(), 1);
    assert!(String::from_utf8(output)
        .expect("utf8 output")
        .contains("Wake from sleep: LG Buddy turned TV off. Restoring."));
}

#[test]
fn run_system_resume_without_native_token_retires_all_system_sleep_state() {
    let config = TestConfigFile::new("entrypoint-native-resume-missing-token-config");
    config.write_sample("HDMI_4");
    config.append_line("tvs_primary_platform=lg_webos");

    let runtime = RuntimeStateLayout::new("entrypoint-native-resume-missing-token-runtime");
    runtime.create_system_marker();
    runtime.create_system_sleep_attempt_marker();
    let cycle_state = runtime.system_dir().join("system_sleep_cycle");
    fs::write(&cycle_state, "outcome=completed\n").expect("create completed cycle state");

    let mut env = TestEnv::new();
    env.set("LG_BUDDY_CONFIG", config.path());
    env.set("LG_BUDDY_SYSTEM_RUNTIME_DIR", runtime.system_dir());

    let mut output = Vec::new();
    run_system_resume(&mut output).expect("missing native token should skip resume");

    runtime.assert_system_marker_absent();
    runtime.assert_system_sleep_attempt_marker_absent();
    assert!(!cycle_state.exists());
    assert!(String::from_utf8(output)
        .expect("utf8 output")
        .contains("No stored native TV credential; skipping unattended TV control."));
}

#[test]
fn run_system_resume_cleans_sleep_state_when_native_token_is_malformed() {
    let config = TestConfigFile::new("entrypoint-native-resume-malformed-token-config");
    config.write_sample("HDMI_4");
    config.append_line("tvs_primary_platform=lg_webos");
    let token_path = config
        .path()
        .parent()
        .expect("config parent")
        .join("tvs/primary/access-token.json");
    fs::create_dir_all(token_path.parent().expect("token parent")).expect("create token directory");
    fs::write(&token_path, "{ malformed").expect("write malformed token");

    let runtime = RuntimeStateLayout::new("entrypoint-native-resume-malformed-token-runtime");
    runtime.create_system_marker();
    runtime.create_system_sleep_attempt_marker();
    let cycle_state = runtime.system_dir().join("system_sleep_cycle");
    fs::write(&cycle_state, "outcome=completed\n").expect("create completed cycle state");

    let mut env = TestEnv::new();
    env.set("LG_BUDDY_CONFIG", config.path());
    env.set("LG_BUDDY_SYSTEM_RUNTIME_DIR", runtime.system_dir());

    let mut output = Vec::new();
    let error = run_system_resume(&mut output)
        .expect_err("malformed native token should remain an actionable error");

    assert!(error.to_string().contains("malformed"));
    runtime.assert_system_marker_absent();
    runtime.assert_system_sleep_attempt_marker_absent();
    assert!(!cycle_state.exists());
}

#[test]
fn run_system_resume_aggressive_policy_restores_without_system_marker() {
    let mut env = TestEnv::new();
    let (tv, config) = native_config(
        "entrypoint-system-resume-aggressive-config",
        "HDMI_2",
        false,
    );
    config.set_value("screen_restore_policy", "aggressive");
    config.set_value("tvs_primary_input", "HDMI_3");
    let nm_online = MockNmOnline::new("entrypoint-system-resume-aggressive-nm-online");
    let nm_online_wrapper =
        nm_online.command_wrapper("entrypoint-system-resume-aggressive-nm-online-wrapper");

    let runtime = RuntimeStateLayout::new("entrypoint-system-resume-aggressive-runtime");
    let cycle_state = runtime.system_dir().join("system_sleep_cycle");
    fs::create_dir_all(runtime.system_dir()).expect("create system runtime dir");
    fs::write(&cycle_state, "outcome=completed\n").expect("create cycle state");

    env.set("LG_BUDDY_CONFIG", config.path());
    env.set("LG_BUDDY_SYSTEM_RUNTIME_DIR", runtime.system_dir());
    env.set("LG_BUDDY_NM_ONLINE", nm_online_wrapper.path());
    env.set("LG_BUDDY_STARTUP_INITIAL_WAKE_DELAY_SECS", "0");
    env.set("LG_BUDDY_TV_ROUTE_WAIT_ATTEMPTS", "1");
    env.set("LG_BUDDY_TV_ROUTE_WAIT_DELAY_MS", "0");

    let mut output = Vec::new();
    run_system_resume(&mut output).expect("aggressive system resume should succeed");

    runtime.assert_system_marker_absent();
    assert!(!cycle_state.exists());
    assert_eq!(
        tv.snapshot().request_uris,
        vec![
            "ssap://tv/switchInput".to_string(),
            "ssap://com.webos.service.tvpower/power/getPowerState".to_string(),
            "ssap://com.webos.applicationManager/getForegroundAppInfo".to_string(),
        ],
        "native aggressive resume must switch input then verify power state and foreground app"
    );
    assert_eq!(tv.snapshot().input, "HDMI_3");
    assert_eq!(nm_online.invocations().len(), 1);
    let output = String::from_utf8(output).expect("utf8 output");
    assert!(output.contains("State file not found. Aggressive restore policy is enabled"));
    assert!(output.contains("Wake from sleep: Restoring display state."));
}

#[test]
fn run_nm_pre_down_uses_logind_property_and_retries_idempotently() {
    let mut env = TestEnv::new();
    let logind = MockSystemLogind::new("entrypoint-nm-pre-down-logind");
    logind.reset();
    logind.set_preparing_for_sleep(true);

    let tv =
        web_os::MockWebOsTv::with_version(web_os::MockWebOsVersion::WebOs24Version92261, "HDMI_2");

    let config = TestConfigFile::new("entrypoint-nm-pre-down-config");
    config.write_sample("HDMI_2");
    config.set_value("tvs_primary_ip", "127.0.0.1");
    config.append_line("tvs_primary_platform=lg_webos");
    let token_dir = config.path().parent().unwrap().join("tvs/primary");
    fs::create_dir_all(&token_dir).unwrap();
    fs::write(
        token_dir.join("access-token.json"),
        r#"{"access_token": "webos-test-access-token"}"#,
    )
    .unwrap();

    let runtime = RuntimeStateLayout::new("entrypoint-nm-pre-down-runtime");

    env.set("DBUS_SYSTEM_BUS_ADDRESS", logind.address());
    env.set("LG_BUDDY_CONFIG", config.path());
    env.set("LG_BUDDY_SYSTEM_RUNTIME_DIR", runtime.system_dir());

    let mut first_output = Vec::new();
    run_command(Command::NetworkManagerPreDown, &mut first_output)
        .expect("NetworkManager pre-down should succeed during system sleep");

    runtime.assert_system_marker_exists();
    runtime.assert_system_sleep_attempt_marker_absent();
    assert_eq!(
        tv.snapshot().request_uris,
        vec![
            "ssap://com.webos.applicationManager/getForegroundAppInfo".to_string(),
            "ssap://com.webos.service.tvpower/power/getPowerState".to_string(),
            "ssap://system/turnOff".to_string(),
        ],
        "pre-sleep must follow the exact native sequence (read input, read power state, power off) and nothing else"
    );
    assert_eq!(tv.snapshot().power_off_count, 1);
    assert!(!tv.snapshot().power_on);
    assert!(String::from_utf8(first_output)
        .expect("utf8 output")
        .contains("logind is preparing for sleep"));

    let mut second_output = Vec::new();
    run_command(Command::NetworkManagerPreDown, &mut second_output)
        .expect("repeated NetworkManager pre-down should stay idempotent");

    // Idempotent repeat: the completed cycle (system marker) short-circuits the
    // second pre-down, so no further TV work is issued.
    assert_eq!(
        tv.snapshot().request_uris.len(),
        3,
        "repeat pre-down must not duplicate TV work: {:?}",
        tv.snapshot().request_uris
    );
    assert_eq!(tv.snapshot().power_off_count, 1);
    runtime.assert_system_marker_exists();
    runtime.assert_system_sleep_attempt_marker_absent();
    assert!(String::from_utf8(second_output)
        .expect("utf8 output")
        .contains("logind is preparing for sleep"));
}

#[test]
fn run_nm_pre_down_skips_network_disconnect_and_clears_stale_attempt() {
    let mut env = TestEnv::new();
    let logind = MockSystemLogind::new("entrypoint-nm-pre-down-not-sleeping-logind");
    logind.reset();
    logind.set_preparing_for_sleep(false);

    let tv =
        web_os::MockWebOsTv::with_version(web_os::MockWebOsVersion::WebOs24Version92261, "HDMI_2");

    let config = TestConfigFile::new("entrypoint-nm-pre-down-not-sleeping-config");
    config.write_sample("HDMI_2");
    config.set_value("tvs_primary_ip", "127.0.0.1");
    config.append_line("tvs_primary_platform=lg_webos");
    let token_dir = config.path().parent().unwrap().join("tvs/primary");
    fs::create_dir_all(&token_dir).unwrap();
    fs::write(
        token_dir.join("access-token.json"),
        r#"{"access_token": "webos-test-access-token"}"#,
    )
    .unwrap();

    let runtime = RuntimeStateLayout::new("entrypoint-nm-pre-down-not-sleeping-runtime");
    runtime.create_system_sleep_attempt_marker();

    env.set("DBUS_SYSTEM_BUS_ADDRESS", logind.address());
    env.set("LG_BUDDY_CONFIG", config.path());
    env.set("LG_BUDDY_SYSTEM_RUNTIME_DIR", runtime.system_dir());

    let mut output = Vec::new();
    run_command(Command::NetworkManagerPreDown, &mut output)
        .expect("ordinary NetworkManager pre-down should fail open");

    runtime.assert_system_sleep_attempt_marker_absent();
    runtime.assert_system_marker_absent();
    assert!(
        tv.snapshot().request_uris.is_empty(),
        "non-sleep pre-down must make no TV calls: {:?}",
        tv.snapshot().request_uris
    );
    assert!(String::from_utf8(output)
        .expect("utf8 output")
        .contains("not preparing for sleep"));
}

#[test]
fn session_dispatcher_skips_screen_action_while_logind_reports_sleep_pending() {
    let mut env = TestEnv::new();
    let logind = MockSystemLogind::new("entrypoint-monitor-sleep-pending-logind");
    logind.reset();
    logind.set_preparing_for_sleep(true);

    let (tv, config) = native_config("entrypoint-monitor-sleep-pending-config", "HDMI_2", false);

    let runtime = RuntimeStateLayout::new("entrypoint-monitor-sleep-pending-runtime");

    env.set("DBUS_SYSTEM_BUS_ADDRESS", logind.address());
    env.set("LG_BUDDY_CONFIG", config.path());
    env.set("LG_BUDDY_SESSION_RUNTIME_DIR", runtime.session_dir());

    let mut output = Vec::new();
    let mut dispatcher = SessionEventDispatcher::new(RuntimeActionExecutor::default());
    dispatcher
        .dispatch_event(&mut output, SessionEvent::Idle)
        .expect("session idle dispatch should succeed");

    runtime.assert_session_marker_absent();
    assert!(tv.snapshot().request_uris.is_empty());
    let output = String::from_utf8(output).expect("utf8 output");
    assert!(
        output.contains("Machine sleep is pending"),
        "output was: {output}"
    );
    assert!(
        output.contains("Skipping session screen action"),
        "output was: {output}"
    );
}

#[test]
fn session_dispatcher_skips_screen_restore_while_system_resume_restore_is_pending() {
    let mut env = TestEnv::new();
    let logind = MockSystemLogind::new("entrypoint-monitor-system-restore-pending-logind");
    logind.reset();
    logind.set_preparing_for_sleep(false);

    let (tv, config) = native_config(
        "entrypoint-monitor-system-restore-pending-config",
        "HDMI_2",
        true,
    );

    let runtime = RuntimeStateLayout::new("entrypoint-monitor-system-restore-pending-runtime");
    runtime.create_session_marker();
    runtime.create_system_marker();

    env.set("DBUS_SYSTEM_BUS_ADDRESS", logind.address());
    env.set("LG_BUDDY_CONFIG", config.path());
    env.set("LG_BUDDY_SESSION_RUNTIME_DIR", runtime.session_dir());
    env.set("LG_BUDDY_SYSTEM_RUNTIME_DIR", runtime.system_dir());

    let mut output = Vec::new();
    let mut dispatcher = SessionEventDispatcher::new(RuntimeActionExecutor::default());
    dispatcher
        .dispatch_event(&mut output, SessionEvent::Active)
        .expect("session active dispatch should succeed");

    runtime.assert_session_marker_exists();
    runtime.assert_system_marker_exists();
    assert!(tv.snapshot().request_uris.is_empty());
    let output = String::from_utf8(output).expect("utf8 output");
    assert!(
        output.contains("System resume restore is pending"),
        "output was: {output}"
    );
    assert!(
        output.contains("Skipping session screen action"),
        "output was: {output}"
    );
}

#[test]
fn run_lifecycle_monitor_uses_logind_resume_signal_and_runtime_restore() {
    let mut env = TestEnv::new();
    let logind = MockSystemLogind::new("entrypoint-lifecycle-logind");
    logind.reset();
    let tv =
        web_os::MockWebOsTv::with_version(web_os::MockWebOsVersion::WebOs24Version92261, "HDMI_2");
    let nm_online = MockNmOnline::new("entrypoint-lifecycle-nm-online");
    let nm_online_wrapper = nm_online.command_wrapper("entrypoint-lifecycle-nm-online-wrapper");

    let config = TestConfigFile::new("entrypoint-lifecycle-config");
    config.write_sample("HDMI_3");
    config.set_value("tvs_primary_ip", "127.0.0.1");
    config.append_line("tvs_primary_platform=lg_webos");
    let token_dir = config.path().parent().unwrap().join("tvs/primary");
    fs::create_dir_all(&token_dir).unwrap();
    fs::write(
        token_dir.join("access-token.json"),
        r#"{"access_token": "webos-test-access-token"}"#,
    )
    .unwrap();

    let runtime = RuntimeStateLayout::new("entrypoint-lifecycle-runtime");
    runtime.create_system_marker();
    runtime.create_system_sleep_attempt_marker();

    env.set("DBUS_SYSTEM_BUS_ADDRESS", logind.address());
    env.set("LG_BUDDY_CONFIG", config.path());
    env.set("LG_BUDDY_SYSTEM_RUNTIME_DIR", runtime.system_dir());
    env.set("LG_BUDDY_NM_ONLINE", nm_online_wrapper.path());
    env.set("LG_BUDDY_STARTUP_INITIAL_WAKE_DELAY_SECS", "0");
    env.set("LG_BUDDY_TV_ROUTE_WAIT_ATTEMPTS", "1");
    env.set("LG_BUDDY_TV_ROUTE_WAIT_DELAY_MS", "0");
    env.set("LG_BUDDY_LIFECYCLE_MONITOR_TEST_EVENT_LIMIT", "1");

    let (done_tx, done_rx) = mpsc::channel();
    let lifecycle_thread = thread::spawn(move || {
        let mut output = Vec::new();
        let result = run_command(Command::Lifecycle, &mut output).map_err(|err| err.to_string());
        done_tx
            .send((result, output))
            .expect("send lifecycle result");
    });

    wait_until(Duration::from_secs(4), || {
        let uris = tv.snapshot().request_uris;
        let set_input_count = uris
            .iter()
            .filter(|uri| uri.as_str() == "ssap://tv/switchInput")
            .count();

        if set_input_count == 0 {
            logind.queue_prepare_for_sleep_signal(false);
        }

        set_input_count == 1
            && !runtime.system_marker_path().exists()
            && !runtime.system_sleep_attempt_marker_path().exists()
    });

    let uris = tv.snapshot().request_uris;
    assert_eq!(
        uris.iter()
            .filter(|uri| uri.as_str() == "ssap://tv/switchInput")
            .count(),
        1,
        "wake restore must switch input exactly once: {uris:?}"
    );
    assert_eq!(
        tv.snapshot().input,
        "HDMI_3",
        "restore must land on the configured input (mock started on HDMI_2)"
    );
    runtime.assert_system_marker_absent();
    runtime.assert_system_sleep_attempt_marker_absent();

    let (result, output) = done_rx
        .recv_timeout(Duration::from_secs(5))
        .expect("lifecycle monitor should exit after test event limit");
    lifecycle_thread
        .join()
        .expect("join lifecycle monitor thread");
    result.expect("lifecycle monitor should succeed");

    assert!(!nm_online.invocations().is_empty());
    let output = String::from_utf8(output).expect("utf8 output");
    assert!(output.contains("Using logind system lifecycle source"));
    assert!(output.contains("System resumed from sleep"));
    assert!(output.contains("Session event `after-resume` requests wake restore"));
    assert!(output.contains("Wake from sleep: LG Buddy turned TV off. Restoring."));
    assert!(!output.contains("stopping lifecycle monitor"));
}

#[test]
fn run_lifecycle_monitor_uses_logind_sleep_signal_for_pre_sleep_power_off() {
    let mut env = TestEnv::new();
    let logind = MockSystemLogind::new("entrypoint-lifecycle-logind-sleep");
    logind.reset();
    let tv =
        web_os::MockWebOsTv::with_version(web_os::MockWebOsVersion::WebOs24Version92261, "HDMI_2");

    let config = TestConfigFile::new("entrypoint-lifecycle-sleep-config");
    config.write_sample("HDMI_2");
    config.set_value("tvs_primary_ip", "127.0.0.1");
    config.append_line("tvs_primary_platform=lg_webos");
    let token_dir = config.path().parent().unwrap().join("tvs/primary");
    fs::create_dir_all(&token_dir).unwrap();
    fs::write(
        token_dir.join("access-token.json"),
        r#"{"access_token": "webos-test-access-token"}"#,
    )
    .unwrap();

    let runtime = RuntimeStateLayout::new("entrypoint-lifecycle-sleep-runtime");

    env.set("DBUS_SYSTEM_BUS_ADDRESS", logind.address());
    env.set("LG_BUDDY_CONFIG", config.path());
    env.set("LG_BUDDY_SYSTEM_RUNTIME_DIR", runtime.system_dir());
    env.set("LG_BUDDY_LIFECYCLE_MONITOR_TEST_EVENT_LIMIT", "1");

    let (done_tx, done_rx) = mpsc::channel();
    let lifecycle_thread = thread::spawn(move || {
        let mut output = Vec::new();
        let result = run_command(Command::Lifecycle, &mut output).map_err(|err| err.to_string());
        done_tx
            .send((result, output))
            .expect("send lifecycle result");
    });

    wait_until(Duration::from_secs(4), || {
        let uris = tv.snapshot().request_uris;
        let power_off_count = uris
            .iter()
            .filter(|uri| uri.as_str() == "ssap://system/turnOff")
            .count();

        if power_off_count == 0 {
            logind.queue_prepare_for_sleep_signal(true);
        }

        power_off_count == 1 && runtime.system_marker_path().exists()
    });

    let uris = tv.snapshot().request_uris;
    assert_eq!(
        uris,
        vec![
            "ssap://com.webos.applicationManager/getForegroundAppInfo".to_string(),
            "ssap://com.webos.service.tvpower/power/getPowerState".to_string(),
            "ssap://system/turnOff".to_string(),
        ],
        "pre-sleep must follow the exact native sequence (read input, read power state, power off) and nothing else: {uris:?}"
    );
    assert!(tv.snapshot().power_off_count == 1);
    runtime.assert_system_marker_exists();

    let (result, output) = done_rx
        .recv_timeout(Duration::from_secs(5))
        .expect("lifecycle monitor should exit after test event limit");
    lifecycle_thread
        .join()
        .expect("join lifecycle monitor thread");
    result.expect("lifecycle monitor should succeed");

    let output = String::from_utf8(output).expect("utf8 output");
    assert!(output.contains("Using logind system lifecycle source"));
    assert!(output.contains("System is preparing for sleep"));
    assert!(output.contains("logind pre-sleep requests TV power-off"));
    assert!(output.contains("Turning off for sleep"));
    assert!(output.contains("Released logind sleep delay inhibitor"));
}

fn wait_until(timeout: Duration, mut condition: impl FnMut() -> bool) {
    let deadline = Instant::now() + timeout;
    loop {
        if condition() {
            return;
        }

        let now = Instant::now();
        assert!(now < deadline, "condition was not met within {:?}", timeout);

        let sleep_for = Duration::from_millis(100).min(deadline.saturating_duration_since(now));
        thread::sleep(sleep_for);
    }
}
