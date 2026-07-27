#![allow(deprecated)]

use dispatch2::Queue;
use enum_map::Enum;
use log::{debug, warn};
use objc2::rc::Retained;
use objc2::runtime::{NSObject, NSObjectProtocol, ProtocolObject};
use objc2::{
    AllocAnyThread, DefinedClass, MainThreadMarker, MainThreadOnly, Message, define_class,
    msg_send, sel,
};
use objc2_app_kit::{
    NSApplication, NSApplicationActivationOptions, NSApplicationActivationPolicy,
    NSApplicationDelegate, NSCellImagePosition, NSEvent, NSEventModifierFlags, NSEventSubtype,
    NSEventType, NSImage, NSMenu, NSMenuDelegate, NSMenuItem, NSRunningApplication, NSSlider,
    NSStatusBar, NSStatusItem, NSView, NSWorkspace,
};
use objc2_foundation::{
    NSAutoreleasePool, NSData, NSDistributedNotificationCenter, NSNotification, NSNotificationName,
    NSPoint, NSRect, NSSize, NSString, NSTimeInterval, NSTimer,
};
use std::cell::RefCell;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex as StdMutex};
use std::thread::sleep;
use std::time::Duration;
use strum::{Display, EnumIter, IntoEnumIterator};
use tokio::select;
use tokio::sync::mpsc::{Receiver, Sender, channel};
use tokio::sync::oneshot;

use goxlr_ipc::{GoXLRCommand, PathTypes};
use goxlr_types::{ChannelName, FaderName, MuteState};

use crate::ICON_MAC;
use crate::events::EventTriggers::Open;
use crate::events::{DaemonState, EventTriggers, TraySnapshot};
use crate::primary_worker::{DeviceCommand, DeviceSender};
use crate::tray::macos::TrayOption::{
    Configure, OpenPathIcons, OpenPathLogs, OpenPathMicProfiles, OpenPathPresets, OpenPathProfiles,
    OpenPathSamples, Quit,
};

// Tags for fader label menu items (100..103)
const FADER_LABEL_TAG_BASE: isize = 100;
// Tags for slider menu items (110..113)
const FADER_SLIDER_TAG_BASE: isize = 110;
// Tag for the headphones output slider
const HEADPHONE_SLIDER_TAG: isize = 120;
// Tag for mute toggle menu item
const MUTE_TOGGLE_TAG: isize = 200;

// Thread-local storage for slider and label references (only accessed from main thread)
thread_local! {
    static SLIDER_REFS: RefCell<Option<[Option<Retained<NSSlider>>; 4]>> = const { RefCell::new(None) };
    static LABEL_REFS: RefCell<Option<[Option<Retained<NSMenuItem>>; 4]>> = const { RefCell::new(None) };
    static HEADPHONE_SLIDER_REF: RefCell<Option<Retained<NSSlider>>> = const { RefCell::new(None) };
    static HEADPHONE_LABEL_REF: RefCell<Option<Retained<NSMenuItem>>> = const { RefCell::new(None) };
    static MUTE_ITEM_REF: RefCell<Option<Retained<NSMenuItem>>> = const { RefCell::new(None) };
}

// MacOS is similar to Windows, except it expects the App loop to exist on the main thread..
pub fn handle_tray(state: DaemonState, tx: Sender<EventTriggers>) -> anyhow::Result<()> {
    // Eventually, we're going to need to spawn a new thread which can cause a shutdown from cocoa,
    // but until then.. eh..
    let show_tray = state.show_tray.clone();

    let (tray_tx, tray_rx) = channel(10);
    tokio::spawn(run_tray(RunParams {
        tray_receiver: tray_rx,
        event_sender: tx.clone(),
        state: state.clone(),
    }));

    debug!("Starting MacOS Tray Runtime..");
    App::create(AppParams {
        sender: tray_tx,
        show_tray,
        state,
        global_tx: tx.clone(),
    });
    debug!("MacOS Tray Runtime Stopped..");

    Ok(())
}

struct RunParams {
    tray_receiver: Receiver<TrayOption>,
    event_sender: Sender<EventTriggers>,
    state: DaemonState,
}

async fn run_tray(mut p: RunParams) {
    loop {
        select! {
            Some(tray) = p.tray_receiver.recv() => {
                debug!("Received Tray Message! {:?}", tray);

                let tx = p.event_sender.clone();
                let _ = match tray {
                    Configure => tx.try_send(EventTriggers::Activate),
                    OpenPathProfiles => tx.try_send(Open(PathTypes::Profiles)),
                    OpenPathMicProfiles => tx.try_send(Open(PathTypes::MicProfiles)),
                    OpenPathPresets => tx.try_send(Open(PathTypes::Presets)),
                    OpenPathSamples => tx.try_send(Open(PathTypes::Samples)),
                    OpenPathIcons => tx.try_send(Open(PathTypes::Icons)),
                    OpenPathLogs => tx.try_send(Open(PathTypes::Logs)),
                    Quit => tx.try_send(EventTriggers::Stop(false))
                };
            },
            () = p.state.shutdown.recv() => {
               debug!("Shutting Down, Attempting to kill the NSApp..");
                unsafe {
                    stop_ns_application();
                    break;
                }
            }
        }
    }
}

unsafe fn stop_ns_application() {
    // First let the NSApplication know it's time to Stop..
    let main_queue = Queue::main();
    main_queue.exec_async(|| {
        let mtm = MainThreadMarker::new().unwrap();
        let app = NSApplication::sharedApplication(mtm);
        app.stop(None);

        // Next, we generate an Application Event..
        let event = NSEvent::otherEventWithType_location_modifierFlags_timestamp_windowNumber_context_subtype_data1_data2(
            NSEventType::ApplicationDefined,
            NSPoint::new(0., 0.),
            NSEventModifierFlags::empty(),
            NSTimeInterval::default(),
            0,
            None,
            NSEventSubtype::WindowExposed.0,
            0,
            0,
        ).unwrap();

        // Then we send it to the NSApplication. The application RunLoop only stops after the 'next'
        // event, so we'll force one to ensure shutdown.
        app.postEvent_atStart(&event, true)
    });
}

#[derive(Display, Debug, Enum, EnumIter, Eq, PartialEq)]
enum TrayOption {
    Configure,
    OpenPathProfiles,
    OpenPathMicProfiles,
    OpenPathPresets,
    OpenPathSamples,
    OpenPathIcons,
    OpenPathLogs,
    Quit,
}

struct App {}

struct AppParams {
    sender: Sender<TrayOption>,
    show_tray: Arc<AtomicBool>,
    state: DaemonState,
    global_tx: Sender<EventTriggers>,
}

impl App {
    pub fn create(p: AppParams) {
        debug!("Preparing Tray..");
        let mtm = MainThreadMarker::new().unwrap();

        // Step 1, create the initial release pool, and base menu..
        unsafe { NSAutoreleasePool::new() };

        // Configure the Application..
        let current = NSRunningApplication::currentApplication();
        current.activateWithOptions(NSApplicationActivationOptions::ActivateIgnoringOtherApps);

        let app = NSApplication::sharedApplication(mtm);
        app.setActivationPolicy(NSApplicationActivationPolicy::Accessory);
        app.activateIgnoringOtherApps(true);

        let status = if p.show_tray.load(Ordering::Relaxed) {
            debug!("Spawning Tray..");
            let status = NSStatusBar::systemStatusBar().statusItemWithLength(-1.);

            let button = status.button(mtm);
            let data = NSData::with_bytes(ICON_MAC);
            if let Some(icon) = NSImage::initWithData(NSImage::alloc(), &data) {
                icon.setSize(NSSize::new(18., 18.));
                icon.setTemplate(false);

                if let Some(button) = button {
                    button.setImage(Some(&*icon));
                    button.setImagePosition(NSCellImagePosition::ImageLeft)
                }
            }

            let has_device = p
                .state
                .tray_state
                .lock()
                .map(|snapshot| snapshot.is_some())
                .unwrap_or(false);
            status.setVisible(has_device);

            Some(status)
        } else {
            None
        };

        // Setting the App Delegate..
        let delegate = UtilityDelegate::new(
            mtm,
            p.sender.clone(),
            p.global_tx.clone(),
            p.state.shutdown_blocking.clone(),
            p.state.usb_tx.clone(),
            p.state.tray_state.clone(),
            status.clone(),
        );
        let object = ProtocolObject::from_ref(&*delegate);
        app.setDelegate(Some(object));

        // Ok, lets add some items to the tray :)
        if let Some(status) = status {
            debug!("Building Menu..");

            let menu = NSMenu::new(mtm);
            let sub_title = NSString::from_str("Open Path");

            // Create the Main Tray Labels..
            let configure = App::get_label(mtm, "Configure GoXLR", Configure);
            let quit = App::get_label(mtm, "Quit", Quit);

            // Create SubMenu Items..
            let profiles = App::get_label(mtm, "Profiles", OpenPathProfiles);
            let mic_profiles = App::get_label(mtm, "Mic Profiles", OpenPathMicProfiles);
            let presets = App::get_label(mtm, "Presets", OpenPathPresets);
            let samples = App::get_label(mtm, "Samples", OpenPathSamples);
            let icons = App::get_label(mtm, "Icons", OpenPathIcons);
            let logs = App::get_label(mtm, "Logs", OpenPathLogs);

            debug!("Generating Sub Menu...");
            let sub_menu = {
                let menu_item = NSMenuItem::new(mtm);
                let menu = NSMenu::new(mtm);

                menu.setTitle(&sub_title);
                menu_item.setTitle(&sub_title);
                menu_item.setSubmenu(Some(&menu));

                menu.addItem(&profiles);
                menu.addItem(&mic_profiles);
                menu.addItem(&App::get_separator(mtm));
                menu.addItem(&presets);
                menu.addItem(&samples);
                menu.addItem(&icons);
                menu.addItem(&App::get_separator(mtm));
                menu.addItem(&logs);

                menu_item
            };

            // Create the Tray Labels
            debug!("Generating Main Menu..");
            menu.addItem(&configure);
            menu.addItem(&App::get_separator(mtm));
            menu.addItem(&sub_menu);
            menu.addItem(&App::get_separator(mtm));
            menu.addItem(&quit);

            // Add volume sliders section
            menu.addItem(&App::get_separator(mtm));

            let fader_labels = ["Fader A", "Fader B", "Fader C", "Fader D"];
            let mut slider_array: [Option<Retained<NSSlider>>; 4] = [None, None, None, None];
            let mut label_array: [Option<Retained<NSMenuItem>>; 4] = [None, None, None, None];

            for (i, fader_label) in fader_labels.iter().enumerate() {
                // Create label item (disabled, shows channel name and volume %)
                let label_item = NSMenuItem::new(mtm);
                let label_title = NSString::from_str(&format!("{}: --", fader_label));
                label_item.setTitle(&label_title);
                label_item.setEnabled(false);
                label_item.setTag(FADER_LABEL_TAG_BASE + i as isize);
                menu.addItem(&label_item);

                // Create slider item with an embedded NSSlider view
                let slider_item = NSMenuItem::new(mtm);
                slider_item.setTag(FADER_SLIDER_TAG_BASE + i as isize);

                let slider = NSSlider::initWithFrame(
                    NSSlider::alloc(mtm),
                    NSRect::new(NSPoint::new(20., 0.), NSSize::new(180., 24.)),
                );
                slider.setMinValue(0.0);
                slider.setMaxValue(255.0);
                slider.setDoubleValue(0.0);
                slider.setContinuous(true);
                slider.setTag(i as isize);

                // Set slider action to our delegate
                unsafe {
                    slider.setTarget(Some(&*delegate));
                    slider.setAction(Some(sel!(slider_changed:)));
                }

                // Wrap slider in a container view for proper menu sizing
                let container = NSView::initWithFrame(
                    NSView::alloc(mtm),
                    NSRect::new(NSPoint::new(0., 0.), NSSize::new(220., 24.)),
                );
                container.addSubview(&slider);
                slider_item.setView(Some(&container));
                menu.addItem(&slider_item);

                slider_array[i] = Some(slider);
                label_array[i] = Some(label_item);
            }

            // Headphones is an output channel rather than a hardware fader. A zero volume is
            // effectively muted, so exposing its volume also provides the expected unmute control.
            menu.addItem(&App::get_separator(mtm));
            let headphone_label = NSMenuItem::new(mtm);
            headphone_label.setTitle(&NSString::from_str("Headphones: --"));
            headphone_label.setEnabled(false);
            menu.addItem(&headphone_label);

            let headphone_slider_item = NSMenuItem::new(mtm);
            let headphone_slider = NSSlider::initWithFrame(
                NSSlider::alloc(mtm),
                NSRect::new(NSPoint::new(20., 0.), NSSize::new(180., 24.)),
            );
            headphone_slider.setMinValue(0.0);
            headphone_slider.setMaxValue(255.0);
            headphone_slider.setDoubleValue(0.0);
            headphone_slider.setContinuous(true);
            headphone_slider.setTag(HEADPHONE_SLIDER_TAG);
            unsafe {
                headphone_slider.setTarget(Some(&*delegate));
                headphone_slider.setAction(Some(sel!(headphone_slider_changed:)));
            }

            let headphone_container = NSView::initWithFrame(
                NSView::alloc(mtm),
                NSRect::new(NSPoint::new(0., 0.), NSSize::new(220., 24.)),
            );
            headphone_container.addSubview(&headphone_slider);
            headphone_slider_item.setView(Some(&headphone_container));
            menu.addItem(&headphone_slider_item);

            // Add mute toggle
            menu.addItem(&App::get_separator(mtm));
            let mute_item = NSMenuItem::new(mtm);
            let mute_title = NSString::from_str("Toggle Mic Mute");
            mute_item.setTitle(&mute_title);
            mute_item.setTag(MUTE_TOGGLE_TAG);
            unsafe {
                mute_item.setTarget(Some(&*delegate));
                mute_item.setAction(Some(sel!(mute_toggle:)));
            }
            menu.addItem(&mute_item);

            // Store references for later updates
            SLIDER_REFS.with(|r| *r.borrow_mut() = Some(slider_array));
            LABEL_REFS.with(|r| *r.borrow_mut() = Some(label_array));
            HEADPHONE_SLIDER_REF.with(|r| *r.borrow_mut() = Some(headphone_slider));
            HEADPHONE_LABEL_REF.with(|r| *r.borrow_mut() = Some(headphone_label));
            MUTE_ITEM_REF.with(|r| *r.borrow_mut() = Some(mute_item));

            // Set menu delegate for menuWillOpen
            let menu_delegate = ProtocolObject::from_ref(&*delegate);
            menu.setDelegate(Some(menu_delegate));

            status.setMenu(Some(&*menu));

            unsafe {
                NSTimer::scheduledTimerWithTimeInterval_target_selector_userInfo_repeats(
                    1.0,
                    &delegate,
                    sel!(refresh_status_item:),
                    None,
                    true,
                );
            }
        }

        // Before we run, register with the observer to see if shutdown is going to happen..
        let workspace = NSWorkspace::sharedWorkspace();
        let notification_center = workspace.notificationCenter();

        // Get the Distributed Notification Center (for Lock / Unlock Notifications)
        let dnc = NSDistributedNotificationCenter::defaultCenter();

        debug!("Registering Event..");
        let event = "NSWorkspaceWillPowerOffNotification";
        let event = NSNotificationName::from_str(event);

        debug!("Registering Class..");
        unsafe {
            notification_center.addObserver_selector_name_object(
                &delegate,
                sel!(computerWillShutDownNotification:),
                Some(&event),
                None,
            );
        }

        // We probably shouldn't share pointers to the senders, but seeing as MacOS locks
        // the entire NS runtime into a single thread, we should be safe here.
        let event = "NSWorkspaceWillSleepNotification";
        let event = NSNotificationName::from_str(event);

        unsafe {
            notification_center.addObserver_selector_name_object(
                &delegate,
                sel!(computerWillSleepNotification:),
                Some(&event),
                None,
            );
        }

        let event = "NSWorkspaceDidWakeNotification";
        let event = NSNotificationName::from_str(event);
        unsafe {
            notification_center.addObserver_selector_name_object(
                &delegate,
                sel!(computerWillWakeNotification:),
                Some(&event),
                None,
            );
        }

        let event = "com.apple.screenIsLocked";
        let event = NSNotificationName::from_str(event);

        unsafe {
            dnc.addObserver_selector_name_object(
                &delegate,
                sel!(screenIsLocked:),
                Some(&event),
                None,
            );
        }

        let event = "com.apple.screenIsUnlocked";
        let event = NSNotificationName::from_str(event);
        unsafe {
            dnc.addObserver_selector_name_object(
                &delegate,
                sel!(screenIsUnlocked:),
                Some(&event),
                None,
            );
        }

        debug!("Running..");
        app.run();
    }

    fn get_label(mtm: MainThreadMarker, label: &str, option: TrayOption) -> Retained<NSMenuItem> {
        unsafe {
            let title = NSString::from_str(label);

            let item = NSMenuItem::new(mtm);
            item.setAction(Some(sel!(menu_item:)));
            item.setTitle(&title);

            // Two approaches for storing enum data in NSMenuItem:
            //
            // 1. Store enum variant index in tag (safer, simpler):
            //    - Convert enum to its index: option as isize
            //    - Retrieve with: TrayOption::iter().nth(item.tag() as usize).unwrap()
            //    - Limited to simple enums without associated data
            //
            // 2. Store pointer to boxed data in tag (more flexible but unsafe):
            //    let data = Box::new(option);
            //    let ptr = Box::into_raw(data);
            //    let tag_value = ptr as usize as isize;
            //    item.setTag(tag_value);
            //
            //    // Retrieve with:
            //    let ptr = item.tag() as usize as *mut TrayOption;
            //    let option = &*ptr;  // Note: must not take ownership to avoid double-free
            //
            //    // WARNING: This causes memory leaks as boxed data is never freed
            //    // Only use when necessary for complex data that can't be encoded as an index

            item.setTag(option as isize);

            item
        }
    }

    fn get_separator(mtm: MainThreadMarker) -> Retained<NSMenuItem> {
        let separator = NSMenuItem::separatorItem(mtm);
        separator.retain();
        separator
    }
}

pub(crate) struct State {
    sender: Sender<TrayOption>,
    global_tx: Sender<EventTriggers>,
    shutdown_signal: Arc<AtomicBool>,
    usb_tx: DeviceSender,
    tray_state: Arc<StdMutex<Option<TraySnapshot>>>,
    status_item: Option<Retained<NSStatusItem>>,
}

define_class! {
    #[unsafe(super(NSObject))]
    #[thread_kind = MainThreadOnly]
    #[name = "UtilityDelegate"]
    #[ivars = State]
    pub(crate) struct UtilityDelegate;

    unsafe impl NSObjectProtocol for UtilityDelegate {}

    unsafe impl NSApplicationDelegate for UtilityDelegate {}

    unsafe impl NSMenuDelegate for UtilityDelegate {
        #[unsafe(method(menuWillOpen:))]
        unsafe fn menu_will_open(&self, _menu: &NSMenu) {
            self.refresh_tray_controls();
        }
    }

    impl UtilityDelegate {
        #[unsafe(method(menu_item:))]
        unsafe fn menu_item(&self, item: &NSMenuItem) {
            if let Some(option) = TrayOption::iter().nth(item.tag() as usize)
                && self.ivars().sender.try_send(option).is_err() {
                    warn!("Failed to send Tray Signal");
                }
        }

        #[unsafe(method(refresh_status_item:))]
        unsafe fn refresh_status_item(&self, _timer: &NSTimer) {
            self.refresh_status_item_visibility();
        }

        #[unsafe(method(slider_changed:))]
        unsafe fn slider_changed(&self, sender: &NSSlider) {
            let fader_index = sender.tag() as usize;
            let volume = sender.doubleValue() as u8;

            let snapshot = if let Ok(lock) = self.ivars().tray_state.lock() {
                lock.clone()
            } else {
                return;
            };

            if let Some(snapshot) = snapshot
                && fader_index < 4
            {
                let (_, channel, _, _) = &snapshot.faders[fader_index];
                let serial = snapshot.serial.clone();
                let channel = *channel;

                let (tx, _rx) = oneshot::channel();
                let _ = self.ivars().usb_tx.try_send(
                    DeviceCommand::RunDeviceCommand(
                        serial,
                        GoXLRCommand::SetVolume(channel, volume),
                        tx,
                    ),
                );

                // Update the label text
                let pct = (volume as f64 / 255.0 * 100.0) as u8;
                let (label, _, _, _) = &snapshot.faders[fader_index];
                let title = format!("{}: {}%", label, pct);
                LABEL_REFS.with(|r| {
                    if let Some(labels) = r.borrow().as_ref()
                        && let Some(label_item) = &labels[fader_index]
                    {
                        label_item.setTitle(&NSString::from_str(&title));
                    }
                });
            }
        }

        #[unsafe(method(headphone_slider_changed:))]
        unsafe fn headphone_slider_changed(&self, sender: &NSSlider) {
            let volume = sender.doubleValue() as u8;
            let snapshot = if let Ok(lock) = self.ivars().tray_state.lock() {
                lock.clone()
            } else {
                return;
            };

            if let Some(snapshot) = snapshot {
                let (tx, _rx) = oneshot::channel();
                let _ = self.ivars().usb_tx.try_send(DeviceCommand::RunDeviceCommand(
                    snapshot.serial,
                    GoXLRCommand::SetVolume(ChannelName::Headphones, volume),
                    tx,
                ));

                let pct = (volume as f64 / 255.0 * 100.0) as u8;
                HEADPHONE_LABEL_REF.with(|r| {
                    if let Some(label) = r.borrow().as_ref() {
                        label.setTitle(&NSString::from_str(&format!("Headphones: {}%", pct)));
                    }
                });
            }
        }

        #[unsafe(method(mute_toggle:))]
        unsafe fn mute_toggle(&self, _sender: &NSMenuItem) {
            let snapshot = if let Ok(lock) = self.ivars().tray_state.lock() {
                lock.clone()
            } else {
                return;
            };

            if let Some(snapshot) = snapshot {
                // Toggle mute on fader A (Mic fader)
                let (_, _, _, current_mute) = &snapshot.faders[0];
                let new_state = match current_mute {
                    MuteState::Unmuted => MuteState::MutedToAll,
                    _ => MuteState::Unmuted,
                };

                let (tx, _rx) = oneshot::channel();
                let _ = self.ivars().usb_tx.try_send(
                    DeviceCommand::RunDeviceCommand(
                        snapshot.serial.clone(),
                        GoXLRCommand::SetFaderMuteState(FaderName::A, new_state),
                        tx,
                    ),
                );
            }
        }

        #[unsafe(method(computerWillShutDownNotification:))]
        unsafe fn computer_will_shutdown(&self, notification: &NSNotification) {
            debug!("Received Shutdown Notification! {:?}", notification);
                // This is pretty similar to Windows, we loop until we're ready to die..
                let _ = self.ivars().global_tx.try_send(EventTriggers::Stop(false));

                // Now wait for the daemon to actually stop..
                loop {
                    if self.ivars().shutdown_signal.load(Ordering::Relaxed) {
                        break;
                    } else {
                        debug!("Waiting..");
                        sleep(Duration::from_millis(100));
                    }
                }
        }

        #[unsafe(method(computerWillSleepNotification:))]
        unsafe fn computer_will_sleep(&self, notification: &NSNotification) {
            debug!("Received Sleep Notification! {:?}", notification);
                // Pretty much copypasta from Windows which behaves in a similar way..
                let (tx, mut rx) = oneshot::channel();

                // Give a maximum of 1 second for a response..
                let milli_wait = 5;
                let max_wait = 1000 / milli_wait;
                let mut count = 0;

                if self.ivars().global_tx.try_send(EventTriggers::Sleep(tx)).is_ok() {
                    debug!("Awaiting Sleep Response..");
                    while rx.try_recv().is_err() {
                        sleep(Duration::from_millis(milli_wait));
                        count += 1;
                        if count > max_wait {
                            debug!("Timeout Exceeded, bailing.");
                            break;
                        }
                    }
                    debug!("Task Completed, allowing MacOS to Sleep");
                }
        }

        #[unsafe(method(computerWillWakeNotification:))]
        unsafe fn computer_will_wake(&self, notification: &NSNotification) {
            debug!("Received Wake Notification! {:?}", notification);
            let (tx, _rx) = oneshot::channel();
            let _ = self.ivars().global_tx.try_send(EventTriggers::Wake(tx));
        }

        #[unsafe(method(screenIsLocked:))]
        unsafe fn screen_is_locked(&self, notification: &NSNotification) {
            debug!("Received Lock Notification.. {:?}", notification);
            let _ = self.ivars().global_tx.try_send(EventTriggers::Lock);
        }

        #[unsafe(method(screenIsUnlocked:))]
        unsafe fn screen_is_unlocked(&self, notification: &NSNotification) {
            debug!("Received Unlock Notification.. {:?}", notification);
            let _ = self.ivars().global_tx.try_send(EventTriggers::Unlock);
        }
    }
}

impl UtilityDelegate {
    fn new(
        mtm: MainThreadMarker,
        sender: Sender<TrayOption>,
        global_tx: Sender<EventTriggers>,
        shutdown_signal: Arc<AtomicBool>,
        usb_tx: DeviceSender,
        tray_state: Arc<StdMutex<Option<TraySnapshot>>>,
        status_item: Option<Retained<NSStatusItem>>,
    ) -> Retained<Self> {
        let delegate = mtm.alloc().set_ivars(State {
            sender,
            global_tx,
            shutdown_signal,
            usb_tx,
            tray_state,
            status_item,
        });

        unsafe { msg_send![super(delegate), init] }
    }

    fn refresh_tray_controls(&self) {
        let snapshot = if let Ok(lock) = self.ivars().tray_state.lock() {
            lock.clone()
        } else {
            return;
        };

        let fader_names = ["Fader A", "Fader B", "Fader C", "Fader D"];

        if let Some(snapshot) = &snapshot {
            for i in 0..4 {
                let (label, _, volume, _) = &snapshot.faders[i];
                let pct = (*volume as f64 / 255.0 * 100.0) as u8;
                let title = format!("{} ({}): {}%", fader_names[i], label, pct);

                // Update label
                LABEL_REFS.with(|r| {
                    if let Some(labels) = r.borrow().as_ref()
                        && let Some(label_item) = &labels[i]
                    {
                        label_item.setTitle(&NSString::from_str(&title));
                        label_item.setEnabled(false);
                    }
                });

                // Update slider value
                SLIDER_REFS.with(|r| {
                    if let Some(sliders) = r.borrow().as_ref()
                        && let Some(slider) = &sliders[i]
                    {
                        slider.setDoubleValue(*volume as f64);
                        slider.setEnabled(true);
                    }
                });
            }

            // Update mute button text
            let (_, _, _, mute_state) = &snapshot.faders[0];
            let mute_text = match mute_state {
                MuteState::Unmuted => "Mute Mic",
                _ => "Unmute Mic",
            };
            MUTE_ITEM_REF.with(|r| {
                if let Some(mute_item) = r.borrow().as_ref() {
                    mute_item.setTitle(&NSString::from_str(mute_text));
                    mute_item.setEnabled(true);
                }
            });

            let headphone_pct = (snapshot.headphone_volume as f64 / 255.0 * 100.0) as u8;
            HEADPHONE_LABEL_REF.with(|r| {
                if let Some(label) = r.borrow().as_ref() {
                    label.setTitle(&NSString::from_str(&format!(
                        "Headphones: {}%",
                        headphone_pct
                    )));
                }
            });
            HEADPHONE_SLIDER_REF.with(|r| {
                if let Some(slider) = r.borrow().as_ref() {
                    slider.setDoubleValue(snapshot.headphone_volume as f64);
                    slider.setEnabled(true);
                }
            });
        } else {
            // No device connected
            for i in 0..4 {
                let title = format!("{}: No Device", fader_names[i]);
                LABEL_REFS.with(|r| {
                    if let Some(labels) = r.borrow().as_ref()
                        && let Some(label_item) = &labels[i]
                    {
                        label_item.setTitle(&NSString::from_str(&title));
                    }
                });
                SLIDER_REFS.with(|r| {
                    if let Some(sliders) = r.borrow().as_ref()
                        && let Some(slider) = &sliders[i]
                    {
                        slider.setDoubleValue(0.0);
                        slider.setEnabled(false);
                    }
                });
            }
            MUTE_ITEM_REF.with(|r| {
                if let Some(mute_item) = r.borrow().as_ref() {
                    mute_item.setTitle(&NSString::from_str("Toggle Mic Mute"));
                    mute_item.setEnabled(false);
                }
            });
            HEADPHONE_LABEL_REF.with(|r| {
                if let Some(label) = r.borrow().as_ref() {
                    label.setTitle(&NSString::from_str("Headphones: No Device"));
                }
            });
            HEADPHONE_SLIDER_REF.with(|r| {
                if let Some(slider) = r.borrow().as_ref() {
                    slider.setDoubleValue(0.0);
                    slider.setEnabled(false);
                }
            });
        }
    }

    fn refresh_status_item_visibility(&self) {
        let has_device = self
            .ivars()
            .tray_state
            .lock()
            .map(|snapshot| snapshot.is_some())
            .unwrap_or(false);

        if let Some(status_item) = &self.ivars().status_item
            && status_item.isVisible() != has_device
        {
            status_item.setVisible(has_device);
        }
    }
}
