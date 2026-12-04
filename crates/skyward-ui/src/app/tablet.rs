use super::*;
use super::testing::*;
use skyward_info::Charge;

    fn tablet_app() -> App {
        let cfg = skyward_config::DeviceConfig::parse(include_str!("../../../../devices/sheng.toml")).unwrap();
        let mut app = App::new(Screen::Home, 3048, 2032, 2.5);
        app.configure_device(&cfg);
        app
    }

    #[test]
    fn closing_sidebar_search_returns_to_the_selected_section() {
        let mut app = tablet_app();
        app.tablet_section(Screen::Settings, 1000);
        app.top_mut().1 = 48.0;
        app.tablet_section(Screen::Search, 1100);
        app.state.search = "backup".into();
        app.act(Action::Open(Screen::Backup), 1150);
        app.act(Action::Back, 1160);
        assert_eq!(app.screen(), Screen::Search);
        assert_eq!(app.state.search, "backup");
        let (f, i) = (fonts(), info());
        let (x, y) = app.frame(&f, &i).hits.iter()
            .find(|h| h.action == Action::CloseSearch).unwrap().rect.centre();
        app.touch(Touch::Down((app.full_width - app.w) as f32 + x, y), &f, 1200);
        app.touch(Touch::Up, &f, 1210);
        assert_eq!(app.screen(), Screen::Settings);
        assert_eq!(app.top().1, 48.0);
        assert!(!app.can_go_back());
        app.tablet_section(Screen::Search, 1300);
        assert!(app.state.search.is_empty());
    }

    #[test]
    fn manual_erase_unlocks_the_sidebar_only_after_its_result() {
        let mut app = tablet_app();
        for (reset, part) in [(false, Part::Updates), (true, Part::Data)] {
            app.erase_started(reset, false, vec![part]);
            assert!(app.tablet_section(Screen::Mount, 1000).is_empty());
            assert_eq!(app.screen(), Screen::Erase);
            app.erase_ended(Ok(()), 1100);
            assert_eq!(app.tablet_section(Screen::Mount, 1200), vec![Effect::Dismiss, Effect::ReadMounts]);
            assert_eq!(app.screen(), Screen::Mount);
        }
        app.erase_started(false, false, vec![Part::Updates]);
        app.erase_ended(Err(EraseStop::Erased), 1300);
        assert_eq!(app.tablet_section(Screen::Search, 1400), vec![Effect::Dismiss]);
        app.act(Action::CloseSearch, 1500);
        assert_eq!(app.screen(), Screen::About);
        app.erase_started(true, true, vec![Part::Data]);
        app.erase_ended(Ok(()), 1600);
        assert!(app.tablet_section(Screen::Mount, 1700).is_empty());
        assert_eq!(app.screen(), Screen::Erase);
    }

    #[test]
    fn sidebar_leaves_finished_local_jobs_and_keeps_rescue_attached() {
        let mut app = tablet_app();
        app.tablet_section(Screen::Install, 1000);
        app.act(Action::Sideload, 1100);
        assert!(app.tablet_section(Screen::Mount, 1200).is_empty());
        assert_eq!(app.screen(), Screen::Installing);
        let done = Event::Finished(Outcome::Ran { wipe_cache: false });
        app.install(done.clone(), 1300);
        assert_eq!(app.tablet_section(Screen::Mount, 1400), vec![Effect::ReadMounts]);
        assert_eq!(app.state.install, Install::Idle);
        app.backup_started(true, Place::UsbDrive, true);
        assert!(app.tablet_section(Screen::Mount, 1500).is_empty());
        assert_eq!(app.screen(), Screen::BackupJob);
        app.backup_ended(BackupEnd::Stopped, 1600);
        assert_eq!(app.tablet_section(Screen::Mount, 1700), vec![Effect::ReadMounts]);
        assert!(app.state.backup_job.is_none());
        app.part_work_started(PartKind::Repair, false);
        app.part_work_ended(Ok(()), 1800);
        assert_eq!(app.tablet_section(Screen::Mount, 1900), vec![Effect::ReadMounts]);
        assert!(app.state.part_work.is_none());
        app.start_rescue();
        app.install(done, 2000);
        assert!(app.tablet_section(Screen::Mount, 2100).is_empty());
        assert_eq!(app.screen(), Screen::Installing);
    }

    #[test]
    fn sidebar_obeys_file_relabel_updater_and_android_work_lifetimes() {
        let mut app = tablet_app();
        app.file_job_started(FileTask::Delete { path: "/example".into() });
        assert!(app.tablet_section(Screen::Mount, 1000).is_empty());
        assert_eq!(app.screen(), Screen::FileJob);
        app.file_job_ended(JobEnd::Failed("read-only".into()), 1100);
        assert_eq!(app.tablet_section(Screen::Mount, 1200), vec![Effect::ReadMounts]);
        assert!(app.state.job.is_none());

        app.open(Screen::Relabel);
        app.relabel_started();
        assert!(app.tablet_section(Screen::Mount, 1300).is_empty());
        assert_eq!(app.screen(), Screen::Relabel);
        app.relabel_ended(JobEnd::Done, 1400);
        assert_eq!(app.tablet_section(Screen::Mount, 1500), vec![Effect::ReadMounts]);
        assert!(app.state.relabel.is_none());

        app.open(Screen::SkywardUpdate);
        app.state.skyward_job = Some(SkywardJob {
            stage: Some(SkywardStage::Write { done: 2, total: 3 }),
            rate: 0, outcome: None, stopping: false,
        });
        assert!(app.tablet_section(Screen::Mount, 1600).is_empty());
        assert_eq!(app.screen(), Screen::SkywardUpdate);
        app.skyward_ended(SkywardEnd::Updated(vec![Slot::A]), 1700);
        assert_eq!(app.tablet_section(Screen::Mount, 1800), vec![Effect::ReadMounts]);

        let mut app = tablet_app();
        app.start_sideload();
        app.install(Event::Finished(Outcome::Ran { wipe_cache: false }), 1900);
        assert!(app.tablet_section(Screen::Mount, 2000).is_empty());
        assert_eq!(app.screen(), Screen::Installing);
        app.part_work_started(PartKind::Unshare, true);
        app.part_work_ended(Ok(()), 2100);
        assert!(app.tablet_section(Screen::Mount, 2200).is_empty());
        assert_eq!(app.screen(), Screen::PartWork);
    }

    #[test]
    fn sidebar_keeps_edits_until_the_file_is_saved() {
        let mut app = tablet_app();
        app.text_opened(&fonts(), "/example".into(), Ok(Some(b"test".to_vec())), 1000);
        app.state.editor.as_mut().unwrap().changed = true;
        assert!(app.tablet_section(Screen::Mount, 1100).is_empty());
        assert_eq!(app.screen(), Screen::Editor);
        assert!(app.state.editor.as_ref().unwrap().changed);
        app.text_saved(Ok(()), 1200);
        assert_eq!(app.tablet_section(Screen::Mount, 1300), vec![Effect::ReadMounts]);
        assert!(app.state.editor.is_none());
    }

    #[test]
    fn tablet_sidebar_opens_dual_boot_and_stays_there_while_switching() {
        let cfg = skyward_config::DeviceConfig::parse(include_str!("../../../../devices/sheng.toml")).unwrap();
        let (f, info) = (fonts(), info());
        let mut app = App::new(Screen::Home, 3048, 2032, 2.5);
        app.configure_device(&cfg);
        app.tick(0);
        let mut canvas = Canvas::new(3048, 2032);
        app.compose(&mut canvas, &f, &info, "12:00", 1000);
        app.state.dual_boot = true;
        app.refresh();
        app.compose(&mut canvas, &f, &info, "12:00", 1100);
        let (x, y) = app.tablet.as_ref().unwrap().section_center(Screen::Systems);
        app.touch(Touch::Down(x, y), &f, 1200);
        let effects = app.touch(Touch::Up, &f, 1210);
        assert_eq!(app.screen(), Screen::Systems);
        assert!(effects.contains(&Effect::ReadSystems));
        app.state.systems_work = Some(SystemsWork::Switching(Who::Other));
        app.compose(&mut canvas, &f, &info, "12:00", 1300);
        let (x, y) = app.tablet.as_ref().unwrap().section_center(Screen::Wipe);
        app.touch(Touch::Down(x, y), &f, 1400);
        assert!(app.touch(Touch::Up, &f, 1410).is_empty());
        assert_eq!(app.screen(), Screen::Systems);
        assert_eq!(app.state.systems_work, Some(SystemsWork::Switching(Who::Other)));
    }

    #[test]
    fn tablet_rotation_can_compose_about_before_the_next_tick() {
        let cfg = skyward_config::DeviceConfig::parse(include_str!("../../../../devices/sheng.toml")).unwrap();
        let (f, info) = (fonts(), info());
        let mut app = App::new(Screen::Home, 3048, 2032, 2.5);
        app.configure_device(&cfg);
        app.tick(1000);
        let mut canvas = Canvas::new(3048, 2032);
        app.compose(&mut canvas, &f, &info, "12:00", 1000);
        for (w, h) in [(2032, 3048), (3048, 2032)] {
            app.resize(w, h);
            canvas = Canvas::new(w, h);
            // The runtime needs this snapshot before it starts the turn animation.
            app.compose(&mut canvas, &f, &info, "12:00", 1500);
            assert_eq!(app.screen(), Screen::About);
        }
    }

    #[test]
    fn resizing_a_tablet_keeps_its_page_and_work_in_both_directions() {
        let cfg = skyward_config::DeviceConfig::parse(include_str!("../../../../devices/sheng.toml")).unwrap();
        let mut app = App::new(Screen::Installing, 3048, 2032, 2.5);
        app.configure_device(&cfg);
        app.state.code = "123456".into();
        app.state.install = Install::Flashing { partition: "system".into(), stage: None };
        for (width, height) in [(2032, 3048), (3048, 2032), (2032, 3048)] {
            app.resize(width, height);
            assert!(app.tablet_mode);
            assert_eq!(app.w, width - width / 3);
            assert_eq!(app.h, height);
            assert_eq!(app.screen(), Screen::Installing);
            assert_eq!(app.state.code, "123456");
            assert!(matches!(&app.state.install, Install::Flashing { partition, .. } if partition == "system"));
            app.resize(width, height);
            assert_eq!(app.w, width - width / 3);
        }
    }

    #[test]
    fn rotation_waits_for_release_and_obeys_the_switch_and_fastboot() {
        use crate::rotation::Rotation;
        let cfg = skyward_config::DeviceConfig::parse(include_str!("../../../../devices/sheng.toml")).unwrap();
        let mut app = App::new(Screen::Home, 3048, 2032, 2.5);
        app.configure_device(&cfg);
        let f = fonts();
        app.touch(Touch::Down(10.0,10.0), &f, 1000);
        app.follow_rotation(Rotation::Right);
        assert_eq!(app.rotation(), Rotation::Native);
        app.touch(Touch::Up, &f, 1010);
        app.follow_rotation(Rotation::Right);
        assert_eq!(app.rotation(), Rotation::Right);
        app.state.auto_rotate = false;
        app.follow_rotation(Rotation::Left);
        assert_eq!(app.rotation(), Rotation::Right, "off keeps the current direction");
        app.state.auto_rotate = true;
        app.sleep(2000);
        assert!(!app.rotation_enabled());
        app.follow_rotation(Rotation::Left);
        assert_eq!(app.rotation(), Rotation::Right);
        app.display_on = true;
        app.stack.push((Screen::Fastboot, 0.0, Focus::Unset));
        assert!(!app.rotation_enabled());
        assert_eq!(app.rotation(), Rotation::Native);
        app.follow_rotation(Rotation::Left);
        assert_eq!(app.state.rotation, Rotation::Right);
        app.stack.pop();
        assert_eq!(app.rotation(), Rotation::Right);
    }

    #[test]
    fn tablet_fastboot_stays_fullscreen_and_recovery_restores_the_sidebar() {
        let cfg = skyward_config::DeviceConfig::parse(include_str!("../../../../devices/sheng.toml")).unwrap();
        let mut app = App::new(Screen::Fastboot, 3048, 2032, 2.5);
        app.configure_device(&cfg);
        assert_eq!(app.w, 3048);
        assert!(app.tablet.is_none());
        assert!(!app.tablet_mode);
        let f = fonts();
        let i = info();
        let mut canvas = Canvas::new(3048, 2032);
        app.tick(1000);
        app.compose(&mut canvas, &f, &i, "12:00", 1000);
        app.enter_recovery();
        app.configure_device(&cfg);
        assert_eq!(app.w, 2032);
        assert!(app.tablet.is_some());
        assert!(app.tablet_mode);
        assert_eq!(app.screen(), Screen::About);
        app.tick(1100);
        app.compose(&mut canvas, &f, &i, "12:00", 1100);
    }

    #[test]
    fn tablet_navigation_stays_beside_details_and_hides_unsupported_vibration() {
        let cfg = skyward_config::DeviceConfig::parse(include_str!("../../../../devices/sheng.toml")).unwrap();
        let f = fonts();
        let i = info();
        let mut app = App::new(Screen::Home, 3048, 2032, 2.5);
        app.state.data = Data::Open;
        app.configure_device(&cfg);
        app.configure_device(&cfg);
        assert_eq!(app.w, 2032, "configuration does not shrink the detail pane twice");
        assert_eq!(app.screen(), Screen::About);
        app.tick(0);
        let mut canvas = Canvas::new(3048, 2032);
        app.compose(&mut canvas, &f, &i, "12:00", 0);
        let mut global = app.theme();
        global.m.w = 3048;
        let mut bar = Canvas::filled(3048, 100, global.pal.bg);
        widgets::status_bar(&mut bar, &global, &f, &app.bar("12:00", &i), global.pal.status);
        assert_eq!(canvas.crop(0, 0, 350, 100).data, bar.crop(0, 0, 350, 100).data,
            "the time uses the left edge of the physical display");
        let (x, y) = app.tablet.as_ref().unwrap().section_center(Screen::Settings);
        app.touch(Touch::Down(x, y), &f, 1000);
        app.touch(Touch::Up, &f, 1010);
        assert_eq!(app.screen(), Screen::Settings);
        assert_eq!(app.tablet_selection(), Screen::Settings);
        let frame = app.frame(&f, &i);
        assert!(!frame.back, "the section is selected from the fixed sidebar");
        assert!(frame.hits.iter().all(|h| !matches!(h.action,
            Action::Slider(Slider::Vibration) | Action::Toggle(Switch::Vibrate))));
        let track = frame.hits.iter().find(|h| h.action == Action::Slider(Slider::Brightness)).unwrap().rect;
        app.end_turn();
        app.compose(&mut canvas, &f, &i, "12:00", 1100);
        // Input coordinates include the sidebar offset; the original controls do not.
        let x = 1016.0 + track.x;
        let cy = track.y + track.h/2.0;
        app.touch(Touch::Down(x, cy), &f, 1200);
        app.touch(Touch::Up, &f, 1210);
        assert!((app.state.brightness - 1.0/4095.0).abs() < 0.00001);
        assert!(search::find_available("vibr", Lang::En, |_| true, app.state.supports_vibration).is_empty());
        app.back(1300);
        assert_eq!(app.screen(), Screen::Settings, "back cannot expose the phone home menu");
        app.stack.push((Screen::Installing, 0.0, Focus::Unset));
        app.state.install = Install::Flashing { partition: "recovery".into(), stage: None };
        assert!(app.tablet_section(Screen::Wipe, 1400).is_empty());
        assert_eq!(app.screen(), Screen::Installing, "sidebar navigation cannot leave partition writes");
    }

    #[test]
    fn a_sidebar_touch_cannot_wake_the_tablet_or_open_a_page_just_after_power_wakes_it() {
        let cfg = skyward_config::DeviceConfig::parse(include_str!("../../../../devices/sheng.toml")).unwrap();
        let mut app = App::new(Screen::Home, 3048, 2032, 2.5);
        app.configure_device(&cfg);
        app.display_on = false;
        let f = fonts();
        app.touch(Touch::Down(150.0, 1700.0), &f, 1000);
        assert!(!app.display_on, "only the power key wakes the dark panel");
        app.touch(Touch::Up, &f, 5000);
        press(&mut app, Key::Power, 6000);
        assert!(app.display_on);
        app.touch(Touch::Down(150.0, 1700.0), &f, 6010);
        app.touch(Touch::Up, &f, 6020);
        assert_eq!(app.screen(), Screen::About);
    }

    #[test]
    fn tablet_screen_off_fade_covers_the_sidebar_and_detail() {
        let cfg = skyward_config::DeviceConfig::parse(include_str!("../../../../devices/sheng.toml")).unwrap();
        let (f, i) = (fonts(), info());
        let mut app = App::new(Screen::Home, 3048, 2032, 2.5);
        app.configure_device(&cfg);
        app.tick(0);
        let mut canvas = Canvas::new(3048, 2032);
        app.compose(&mut canvas, &f, &i, "12:00", 1000);
        assert!(canvas.data.iter().any(|&v| v != 0));
        press(&mut app, Key::Power, 1100);
        app.tick(1465);
        app.compose(&mut canvas, &f, &i, "12:00", 1465);
        assert!(canvas.data.as_chunks::<4>().0.iter().all(|p| p[..3] == [0, 0, 0]),
            "both panes and the full-width status bar fade to black");
    }

    #[test]
    fn tablet_charging_covers_both_panes_and_dismisses_without_selecting_a_section() {
        let cfg = skyward_config::DeviceConfig::parse(include_str!("../../../../devices/sheng.toml")).unwrap();
        let f = fonts();
        let i = DeviceInfo { battery: Some(battery_at(64, Charge::Charging)), ..info() };
        let mut app = App::new(Screen::Home, 3048, 2032, 2.5);
        app.configure_device(&cfg);
        app.tick(0);
        let mut canvas = Canvas::new(3048, 2032);
        app.compose(&mut canvas, &f, &i, "12:00", 1000);
        assert!(app.dither.is_some(), "the About page has a detail-width dither");
        let (x, y) = app.tablet.as_ref().unwrap().section_center(Screen::Settings);
        app.plugged(1100, true);
        app.tick(2000);
        app.compose(&mut canvas, &f, &i, "12:00", 2000);
        let center_foot = ((canvas.h - 4) * canvas.w + canvas.w / 2) as usize * 4;
        assert!(canvas.data[center_foot + 2] > 40, "charging art spans the physical display");
        app.touch(Touch::Down(x, y), &f, 2010);
        app.touch(Touch::Up, &f, 2020);
        assert!(!app.charge_shown());
        assert_eq!(app.screen(), Screen::About, "dismissing the overlay does not press the sidebar beneath");
        app.tick(2400);
        app.compose(&mut canvas, &f, &i, "12:00", 2400);
        assert_eq!(app.w, 2032, "the detail pane keeps its own width after charging");
    }
