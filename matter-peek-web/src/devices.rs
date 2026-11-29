//! The Devices page: the devices on our fabric, each with its live health,
//! tags, update and actions, and on the back of its card its controls; and
//! the logs popup.

use yew::html::Scope;
use yew::prelude::*;

use matter_peek_core::api::{self, display, query};

use crate::datamodel::controls;
use crate::filter::{filter, vendor_term, FilterMsg};
use crate::icons::{device_type_icon, icon, kind_class, kind_icon, Icon};
use crate::ui;
use crate::{
    input_value, log_intent_file, log_intent_name, network, select_value, App, Ask, LiveSub,
    LogsView, Msg, SubConn, Tab,
};

impl App {
    /// The devices on our fabric.
    pub(crate) fn view_devices_tab(&self, link: &Scope<Self>) -> Html {
        let visible = self.visible_devices();
        let flipped = visible
            .iter()
            .filter(|d| self.flipped.contains(&d.handle.node_id))
            .count();
        let face = match flipped {
            0 => Some(false),
            n if n == visible.len() => Some(true),
            _ => None,
        };

        let count = self.stored.len();
        let live = self
            .stored
            .iter()
            .filter(|d| {
                matches!(
                    self.subs.get(&d.handle.node_id).map(|sub| sub.conn),
                    Some(SubConn::Live { .. })
                )
            })
            .count();
        let fabric = self
            .visible_fabric()
            .map(|fabric| fabric.name.clone())
            .unwrap_or_else(|| "our fabric".into());
        let shown = if visible.len() < count {
            format!("{} of ", visible.len())
        } else {
            String::new()
        };
        let subtitle = if count == 0 {
            html! { format!("The devices on {fabric}, live") }
        } else {
            html! {
                <>
                    { format!("{shown}{count} device{} on {fabric}", if count == 1 { "" } else { "s" }) }
                    <span class="dot-sep"></span>
                    <span class="live-count">{ format!("{live} live") }</span>
                </>
            }
        };

        let actions = html! {
            <>
                if count > 0 {
                    { self.view_filter_box(link) }
                }
                if !visible.is_empty() {
                    { ui::face_switch(face, false, link.callback(Msg::FlipAll)) }
                }
                { ui::icon_button(Icon::Sync, "Sync", classes!("is-tinted", self.syncing.then_some("is-spinning")),
                    self.busy_stored || self.syncing,
                    Some("Add the devices on our fabric missing from the list, and refresh the others"),
                    link.callback(|_| Msg::Sync)) }
            </>
        };

        let body = if self.stored.is_empty() {
            if self.loading_list || self.syncing {
                let text = if self.loading_list {
                    "Reading the devices…"
                } else {
                    "Looking for our devices on the network…"
                };
                html! {
                    <div class="empty-state">
                        <span class="loader is-large"></span>
                        <p class="empty-state-text">{ text }</p>
                    </div>
                }
            } else {
                ui::empty_state(
                    Icon::Devices,
                    "No devices yet",
                    "Commission a device, and it shows up here with its live health.",
                    ui::icon_button(
                        Icon::Commission,
                        "Commission a device",
                        classes!("is-link"),
                        false,
                        None,
                        link.callback(|_| Msg::SelectTab(Tab::Commission)),
                    ),
                )
            }
        } else if visible.is_empty() {
            ui::empty_state(
                Icon::Search,
                "No matches",
                &format!("No device matches “{}”.", self.filter.trim()),
                html! {
                    <button class="button is-soft"
                        onclick={link.callback(|_| filter(FilterMsg::Clear))}>
                        { "Clear the filter" }
                    </button>
                },
            )
        } else {
            html! {
                <div class="device-grid">
                    { for visible.into_iter().map(|d| self.view_device_card(d, link)) }
                </div>
            }
        };
        let body = html! {
            <>
                { self.view_filter_error() }
                { body }
                { self.view_advertised(link) }
            </>
        };

        html! {
            <>
                { ui::page_header("Devices", subtitle, actions) }
                { body }
            </>
        }
    }

    /// The devices the network advertises on other controllers' fabrics
    /// only, once looked for.
    fn view_advertised(&self, link: &Scope<Self>) -> Html {
        let others = self
            .advertised
            .as_ref()
            .map(|all| all.iter().filter(|d| !d.ours()).collect::<Vec<_>>());

        html! {
            <section class="advertised">
                <div class="advertised-head">
                    <div class="advertised-intro">
                        <h2 class="advertised-title">{ "On other fabrics only" }</h2>
                        <p class="advertised-text">
                            { "Devices commissioned by other controllers. To add one, open a \
                               commissioning window on it in its controller's app (share it, or \
                               pair it with another app), then commission it here with the code \
                               shown." }
                        </p>
                    </div>
                    { ui::icon_button(Icon::Radar, "Look", classes!("is-soft", self.looking.then_some("is-loading")),
                        self.looking, Some("Browse the network for commissioned devices"),
                        link.callback(|_| Msg::LookAdvertised)) }
                </div>
                if let Some(others) = others {
                    if others.is_empty() {
                        <p class="advertised-none">
                            { "None: every commissioned device on the network is on a fabric of ours." }
                        </p>
                    } else {
                        <div class="advertised-grid">
                            { for others.into_iter().map(view_advertised_device) }
                        </div>
                    }
                }
            </section>
        }
    }

    fn view_device_card(&self, d: &api::DeviceInfo, link: &Scope<Self>) -> Html {
        let node_id = d.handle.node_id;
        let busy = self.device_busy(node_id);
        let live = self.subs.get(&node_id);
        // Only Refresh and the actions not needing the device remain offline.
        let (offline, pill) = self.device_state(node_id);
        // What needs the device to answer: not while it sleeps long.
        let unreachable = offline || self.asleep(d);

        let hardware = d.hardware_version().unwrap_or_else(|| "—".into());
        let software = d.software_version().unwrap_or_else(|| "—".into());
        let flipped = self.flipped.contains(&node_id);

        html! {
            <div class={classes!("flip-card", flipped.then_some("is-flipped"),
                self.turning.contains(&node_id).then_some("is-turning"))}>
            <div class="flip-inner"
                onanimationend={link.batch_callback(move |e: AnimationEvent| {
                    e.animation_name().starts_with("card-to-").then_some(Msg::Turned(node_id))
                })}>
            <article class={classes!("device-card", "flip-front", offline.then_some("is-offline"))}
                inert={flipped.then_some("")}>
                { self.view_device_head(d, false, pill.clone(), link) }

                <dl class="device-facts">
                    <div>
                        <dt>{ "Product" }</dt>
                        <dd>{ d.product().unwrap_or_else(|| "—".into()) }</dd>
                    </div>
                    <div>
                        <dt>{ "Node" }</dt>
                        <dd class="mono" title={format!("Fabric {}", d.handle.fabric_index)}>
                            { display::hex_u64(node_id) }
                        </dd>
                    </div>
                    <div>
                        <dt>{ "Versions" }</dt>
                        <dd class="device-versions">
                            <span>{ format!("HW {hardware}") }</span>
                            <span>{ format!("SW {software}") }</span>
                        </dd>
                    </div>
                </dl>

                { self.view_fabrics_row(node_id, live, link) }
                { view_health_row(d, link) }
                { view_check_ins(d, busy || offline, link) }
                { self.view_health(live, offline) }
                { self.view_tags(d, link) }
                { self.view_device_update(d, offline, link) }

                <footer class="device-actions">
                    <div class="device-actions-main">
                    if self.asleep(d) && !offline {
                        { self.view_asleep(d) }
                    } else {
                        { ui::icon_button(Icon::Identify, "Identify", classes!("is-small", "is-soft"),
                            busy || unreachable, Some("Make it identify itself for 3 s, as it can: a light, a beep, a display…"),
                            link.callback(move |_| Msg::Identify(node_id))) }
                        { ui::icon_button(kind_icon(d.network).unwrap_or(Icon::Globe), "Network",
                            classes!("is-small", "is-soft"), unreachable, Some("Its networks and interfaces"),
                            link.callback(move |_| Msg::OpenNetwork(node_id))) }
                        if crash_signs(d) {
                            { ui::icon_button(Icon::Logs, "Logs", classes!("is-small", "is-soft", "is-attention"),
                                unreachable,
                                Some("There are signs of a crash: its crash log, if it keeps one, may tell more"),
                                link.callback(move |_| Msg::OpenLogs(node_id))) }
                        } else {
                            { ui::icon_button(Icon::Logs, "Logs", classes!("is-small", "is-soft"), unreachable,
                                Some("Retrieve its diagnostic logs"),
                                link.callback(move |_| Msg::OpenLogs(node_id))) }
                        }
                        { ui::icon_button(Icon::Chip, "Memory", classes!("is-small", "is-soft"), unreachable,
                            Some("Its heap, and the stacks of its tasks"),
                            link.callback(move |_| Msg::Memory(crate::memory::MemoryMsg::Open(node_id)))) }
                        { ui::icon_button(Icon::Model, "Model", classes!("is-small", "is-soft"), unreachable,
                            Some("Its endpoints, clusters, attributes and commands"),
                            link.callback(move |_| Msg::Model(crate::datamodel::ModelMsg::Open(node_id)))) }
                        { ui::icon_button(Icon::Clock, "Clock", classes!("is-small", "is-soft"), unreachable,
                            Some("Its clock; set it from ours"),
                            link.callback(move |_| Msg::Clock(crate::clock::ClockMsg::Open(node_id)))) }
                        { ui::icon_button(Icon::Share, "Share", classes!("is-small", "is-soft"), unreachable,
                            Some("Let another app (Google Home, Home Assistant, …) commission it too"),
                            link.callback(move |_| Msg::Share(crate::share::ShareMsg::Open(node_id)))) }
                    }
                    </div>
                    <div class="device-actions-end">
                        if d.remembered {
                            <button class="icon-action is-on" disabled={busy}
                                title="Remembered: forget it, and its tags; it stays on our fabric"
                                onclick={link.callback(move |_| Msg::Ask(Ask::Forget(node_id)))}>
                                { icon(Icon::Remember, 18) }
                            </button>
                        } else {
                            <button class="icon-action" disabled={busy}
                                title="Remember it: keep a record, so it can be tagged and stays listed while offline"
                                onclick={link.callback(move |_| Msg::Remember(node_id))}>
                                { icon(Icon::Remember, 18) }
                            </button>
                        }
                        <button class="icon-action is-danger" disabled={busy}
                            title="Decommission it: remove it from our fabric"
                            onclick={link.callback(move |_| Msg::Ask(Ask::Decommission(node_id)))}>
                            { icon(Icon::Trash, 18) }
                        </button>
                    </div>
                </footer>
            </article>
            { self.view_device_back(d, flipped, unreachable, pill, link) }
            </div>
            </div>
        }
    }

    /// Whether a device that sleeps long is kept awake, as a two-state switch
    /// in a pill, which says how long it sleeps, or that it is awake.
    fn view_stay_awake(
        &self,
        d: &api::DeviceInfo,
        sleep: display::Sleep,
        link: &Scope<Self>,
    ) -> Html {
        let node_id = d.handle.node_id;
        let on = d.stay_awake;
        let awake = self.awake_secs(node_id);
        let hint = wake_hint(d)
            .map(|hint| format!(" To wake it now: {hint}."))
            .unwrap_or_default();

        let label = match (on, awake) {
            (true, Some(_)) => "Awake".to_string(),
            (true, None) => "Waking…".to_string(),
            (false, Some(secs)) => format!("Awake {secs} s"),
            (false, None) => sleep.label,
        };
        let title = if on {
            format!("Kept awake, 10 min at most: turn it off to let it sleep.{hint}")
        } else {
            format!(
                "{}. Turn it on to keep it awake once it wakes up, 10 min at most.{hint}",
                sleep.text
            )
        };

        html! {
            <button class={classes!("pill", "stay-awake", if awake.is_some() { "is-up" } else { "is-lit" },
                on.then_some("is-on"))}
                role="switch" aria-checked={on.to_string()} {title}
                onclick={link.callback(move |_| Msg::StayAwake(node_id, !on))}>
                <span class="stay-awake-track"><span class="stay-awake-knob"></span></span>
                { label }
            </button>
        }
    }

    /// What a card says instead of its actions while the device sleeps long.
    fn view_asleep(&self, d: &api::DeviceInfo) -> Html {
        let every = d
            .details
            .icd
            .as_ref()
            .and_then(|icd| icd.idle_mode_secs)
            .map(|secs| format!(" · wakes up every {}", display::short_duration(secs.into())))
            .unwrap_or_default();
        let hint = wake_hint(d)
            .map(|hint| format!(" · to wake it now: {hint}"))
            .unwrap_or_default();
        let what = if d.stay_awake { "Waking" } else { "Asleep" };

        html! {
            <p class="device-asleep">
                { icon(Icon::Clock, 16) }
                <span>{ format!("{what}{every}{hint}") }</span>
            </p>
        }
    }

    /// A device card's header, the same on both faces; Refresh re-reads what
    /// the face shows: its health, or its `controls`.
    fn view_device_head(
        &self,
        d: &api::DeviceInfo,
        controls: bool,
        pill: Html,
        link: &Scope<Self>,
    ) -> Html {
        let node_id = d.handle.node_id;
        let refresh: fn(u64) -> Msg = if controls {
            Msg::CardRefresh
        } else {
            Msg::Refresh
        };
        // Its network, vendor and type also filter by them.
        let tile = html! {
            <span class={classes!("tile-icon", kind_class(d.network))}
                title={d.network.map(|kind| kind.label())}>
                { icon(device_type_icon(d.device_type()).or(kind_icon(d.network)).unwrap_or(Icon::Chip), 22) }
            </span>
        };
        let tile = match d.network.and_then(query::network_word) {
            Some(net) => self.filter_chip(format!("net:{net}"), tile, link),
            None => tile,
        };
        let vendor = html! { d.vendor().unwrap_or_else(|| "Unknown vendor".into()) };
        let vendor = match vendor_term(d) {
            Some(term) => self.filter_chip(term, vendor, link),
            None => vendor,
        };

        html! {
            <header class="device-head">
                { tile }
                <div class="device-title">
                    <h2>{ d.title() }</h2>
                    <p>
                        if let Some(name) = d.device_type().and_then(display::device_type_name) {
                            { self.filter_chip(format!("type:{}", query::slug(&name)),
                                html! { <span class="device-type">{ name }</span> }, link) }
                            <span class="dot-sep"></span>
                        }
                        { vendor }
                        if d.is_test_vendor() {
                            { self.filter_chip("is:test-vendor".into(),
                                ui::pill("Test vendor", Some("is-warning"), None), link) }
                        }
                        if let Some(sleep) = d.sleep() {
                            if sleep.long {
                                { self.view_stay_awake(d, sleep, link) }
                            } else {
                                { self.filter_chip(sleep_term(d),
                                    ui::pill(&sleep.label, Some("is-sit"), Some(sleep.text)), link) }
                            }
                        }
                    </p>
                </div>
                <div class="device-head-end">
                    { pill }
                    <button class={classes!("icon-action", self.refreshing(node_id).then_some("is-loading"))}
                        title="Refresh" disabled={self.device_busy(node_id)}
                        onclick={link.callback(move |_| refresh(node_id))}>
                        { icon(Icon::Refresh, 18) }
                    </button>
                    { ui::face_switch(Some(controls), true, link.callback(move |c| Msg::Flip(node_id, c))) }
                </div>
            </header>
        }
    }

    /// The back of a device's card: the controls of its application
    /// endpoints, while `flipped`, and while it turns away.
    fn view_device_back(
        &self,
        d: &api::DeviceInfo,
        flipped: bool,
        offline: bool,
        pill: Html,
        link: &Scope<Self>,
    ) -> Html {
        let node_id = d.handle.node_id;
        let busy = self.device_busy(node_id);
        let shown = flipped || self.turning.contains(&node_id);
        let model = self.card_models.get(&node_id).filter(|_| shown);
        // The application endpoints with controls, or with events.
        let endpoints: Vec<_> = model
            .map(|model| {
                model
                    .endpoints
                    .iter()
                    .filter(|e| {
                        e.id != 0
                            && (controls::any(e, true)
                                || model.events.iter().any(|ev| ev.endpoint == e.id))
                    })
                    .collect()
            })
            .unwrap_or_default();
        let on_act = link.callback(move |action| Msg::CardAct(node_id, action));

        let body = match model {
            _ if !shown => html! {},
            None if self.asleep(d) => html! {
                <div class="card-controls-state">
                    { icon(Icon::Clock, 16) }
                    <span>{ format!("Asleep: its controls are read once it wakes up{}.", wakes_every(d)) }</span>
                </div>
            },
            None if offline => html! {
                <p class="card-controls-state">{ "No controls while it is offline." }</p>
            },
            None => html! {
                <div class="card-controls-state">
                    <span class="loader"></span>
                    <span>{ "Reading its controls…" }</span>
                </div>
            },
            Some(_) if endpoints.is_empty() => html! {
                <p class="card-controls-state">{ "Nothing to control here; its data model has the rest." }</p>
            },
            Some(model) => html! {
                { for endpoints.iter().map(|e| html! {
                    <section class="card-controls-endpoint">
                        if endpoints.len() > 1 {
                            <p class="card-controls-title">
                                { e.device_types.iter()
                                    .filter_map(|t| display::device_type_name(t.id))
                                    .collect::<Vec<_>>()
                                    .join(", ") }
                                <span class="dm-id">{ format!("endpoint {}", e.id) }</span>
                            </p>
                        }
                        { controls::view(model, e, true, busy || offline, &on_act) }
                        if let Some(event) = model.events.iter().rev().find(|ev| ev.endpoint == e.id && ev.priority != api::EventPriority::Debug) {
                            <p class="card-event" title={format!("Event #{}", event.number)}>
                                { icon(Icon::Bolt, 14) }
                                <span class="card-event-what">{ crate::datamodel::event_brief(event) }</span>
                                <span class="card-event-when">{ crate::datamodel::event_time(event) }</span>
                            </p>
                        }
                    </section>
                }) }
            },
        };

        html! {
            <article class={classes!("device-card", "flip-back", offline.then_some("is-offline"))}
                inert={(!flipped).then_some("")}>
                { self.view_device_head(d, true, pill, link) }
                <div class="card-controls">
                    { body }
                    if let Some(error) = self.card_errors.get(&node_id) {
                        <p class="dm-outcome is-error">{ error.clone() }</p>
                    }
                </div>
                <footer class="device-actions">
                    <div class="device-actions-main">
                        { ui::icon_button(Icon::Model, "Model", classes!("is-small", "is-soft"), offline,
                            Some("Its endpoints, clusters, attributes and commands"),
                            link.callback(move |_| Msg::Model(crate::datamodel::ModelMsg::Open(node_id)))) }
                    </div>
                </footer>
            </article>
        }
    }

    /// A device's live health: what it reports, as tiles.
    fn view_health(&self, sub: Option<&LiveSub>, offline: bool) -> Html {
        let default = LiveSub::default();
        let health = &sub.unwrap_or(&default).health;
        let g = health.general.unwrap_or_default();

        let tiles = [
            (Icon::Clock, "Uptime", g.up_time_secs.map(display::duration)),
            (
                Icon::Reboot,
                "Reboots",
                g.reboot_count.map(|count| count.to_string()),
            ),
            (
                Icon::Timer,
                "Operating",
                g.total_operational_hours.map(display::hours_duration),
            ),
        ]
        .into_iter()
        .filter_map(|(glyph, label, value)| value.map(|value| (glyph, label, value)))
        .collect::<Vec<_>>();

        if tiles.is_empty() {
            let text = if offline {
                "No health while it is offline."
            } else {
                "Waiting for its first report…"
            };
            return html! { <p class="device-health-empty">{ text }</p> };
        }

        html! {
            <div class="health-tiles">
                { for tiles.into_iter().map(|(glyph, label, value)| html! {
                    <div class="health-tile">
                        <span class="health-tile-icon">{ icon(glyph, 16) }</span>
                        <div>
                            <p class="health-label">{ label }</p>
                            <p class="health-value">{ value }</p>
                        </div>
                    </div>
                }) }
            </div>
        }
    }

    /// A device's tags, and their editor for a remembered one.
    /// A card's fabrics: the controllers it belongs to, opening their popup.
    fn view_fabrics_row(&self, node_id: u64, sub: Option<&LiveSub>, link: &Scope<Self>) -> Html {
        let Some(health) = sub.map(|sub| &sub.health) else {
            return html! {};
        };
        let Some(list) = health.fabrics.as_ref() else {
            return html! {};
        };

        html! {
            <button class="device-fabrics" title="The controllers it belongs to"
                onclick={link.callback(move |_| Msg::Fabrics(crate::fabrics::FabricsMsg::Open(node_id)))}>
                <span class="device-fabrics-label">{ icon(Icon::Fabrics, 14) }{ "Fabrics" }</span>
                <span class="device-fabrics-chips">
                    { for list.iter().map(|fabric| html! {
                        <span class={classes!("fabric-chip", fabric.ours.then_some("is-ours"))}>
                            { fabric.name() }
                        </span>
                    }) }
                </span>
                if let Some(supported) = health.supported_fabrics {
                    <span class="device-fabrics-count">{ format!("{} of {supported}", list.len()) }</span>
                }
                { icon(Icon::ChevronRight, 16) }
            </button>
        }
    }

    fn view_tags(&self, d: &api::DeviceInfo, link: &Scope<Self>) -> Html {
        let node_id = d.handle.node_id;

        if self.editing_tags == Some(node_id) {
            let text = self
                .tag_inputs
                .get(&node_id)
                .cloned()
                .unwrap_or_else(|| d.tags.join(", "));

            return html! {
                <div class="field has-addons tag-editor">
                    <div class="control is-expanded has-icons-left">
                        <input class="input is-small" placeholder="kitchen, ground floor"
                            value={text}
                            oninput={link.callback(move |e: InputEvent| Msg::TagsInput(node_id, input_value(e)))} />
                        <span class="icon is-small is-left">{ icon(Icon::Tag, 14) }</span>
                    </div>
                    <div class="control">
                        <button class="button is-small is-link" disabled={self.device_busy(node_id)}
                            title="Save the tags"
                            onclick={link.callback(move |_| Msg::SaveTags(node_id))}>
                            { icon(Icon::Check, 16) }
                        </button>
                    </div>
                    <div class="control">
                        <button class="button is-small" title="Cancel"
                            onclick={link.callback(|_| Msg::EditTags(None))}>
                            { icon(Icon::Close, 16) }
                        </button>
                    </div>
                </div>
            };
        }

        if !d.remembered {
            return html! {};
        }

        html! {
            <div class="device-tags">
                { for d.tags.iter().map(|tag| self.filter_chip(
                    format!("tag:{}", query::slug(tag)),
                    html! { <span class="tag-chip">{ icon(Icon::Tag, 12) }{ tag.clone() }</span> },
                    link,
                )) }
                <button class="tag-edit" title="Edit the tags"
                    onclick={link.callback(move |_| Msg::EditTags(Some(node_id)))}>
                    { icon(if d.tags.is_empty() { Icon::Plus } else { Icon::Edit }, 13) }
                    { if d.tags.is_empty() { "Add tags" } else { "Edit" } }
                </button>
            </div>
        }
    }

    /// The images a device can update to: for its vendor and product, and newer
    /// than what it runs.
    pub(crate) fn applicable<'a>(
        &'a self,
        d: &'a api::DeviceInfo,
    ) -> impl Iterator<Item = &'a api::OtaImageInfo> + 'a {
        self.ota_images
            .iter()
            .filter(move |image| image.applies_to(d))
    }

    /// A device card's update strip, when there is an image for it or an
    /// update going on.
    fn view_device_update(&self, d: &api::DeviceInfo, offline: bool, link: &Scope<Self>) -> Html {
        let node_id = d.handle.node_id;
        let images = self.applicable(d).collect::<Vec<_>>();
        let status = self.ota_status.get(&node_id);
        let progress = self.ota_progress.get(&node_id);

        if images.is_empty() && status.is_none() {
            return html! {};
        }

        let chosen = self
            .ota_choice
            .get(&node_id)
            .cloned()
            .or_else(|| images.first().map(|image| image.name.clone()));
        let title = match (progress, images.first()) {
            (Some(api::OtaProgress::Applied { version }), _) => {
                format!("Updated to {}", display::hex_u32(*version))
            }
            (_, Some(image)) if images.len() == 1 => {
                format!("Update available: {}", image.version_str)
            }
            (_, Some(_)) => format!("{} updates available", images.len()),
            (_, None) => "Update".to_string(),
        };
        let applied = matches!(progress, Some(api::OtaProgress::Applied { .. }));
        let failed = matches!(progress, Some(api::OtaProgress::Failed { .. }));
        // Announced, offered, downloading or applying: one at a time.
        let running = self.ota_announcing.contains(&node_id)
            || progress.is_some_and(api::OtaProgress::in_progress);
        let percent = match progress {
            Some(api::OtaProgress::Downloading { percent }) => Some(*percent),
            _ => None,
        };
        let remaining = percent
            .and(self.ota_remaining.get(&node_id))
            .map(|secs| format!(" · about {} left", display::duration(*secs)));

        html! {
            <div class={classes!("device-update", applied.then_some("is-done"), failed.then_some("is-failed"))}>
                <span class="device-update-icon">
                    { icon(if applied { Icon::CheckCircle } else if failed { Icon::XCircle } else { Icon::UpdateArrow }, 20) }
                </span>
                <div class="device-update-text">
                    <p class="device-update-title">{ title }</p>
                    if let Some(status) = status {
                        <p class="device-update-status">{ status.clone() }{ remaining.unwrap_or_default() }</p>
                    }
                    if let Some(percent) = percent {
                        <progress class="progress is-small is-link mt-1" value={percent.to_string()} max="100"></progress>
                    }
                </div>
                if !images.is_empty() {
                    <div class="device-update-actions">
                        if images.len() > 1 {
                            <div class="select is-small">
                                <select onchange={link.callback(move |e: Event| Msg::OtaChoose(node_id, select_value(e)))}>
                                    { for images.iter().map(|image| html! {
                                        <option value={image.name.clone()}
                                            selected={chosen.as_deref() == Some(image.name.as_str())}>
                                            { format!("{} ({})", image.version_str, image.version) }
                                        </option>
                                    }) }
                                </select>
                            </div>
                        }
                        <button class="button is-small is-link" disabled={offline || running}
                            title={running.then_some("An update is under way")}
                            onclick={link.callback(move |_| Msg::OtaUpdate(node_id))}>
                            { if failed { "Retry" } else { "Update" } }
                        </button>
                    </div>
                }
            </div>
        }
    }

    /// Full-screen popup to retrieve, read and download a device's logs.
    pub(crate) fn view_logs_modal(&self, link: &Scope<Self>) -> Html {
        let Some(logs) = &self.logs else {
            return html! {};
        };

        let title = self.device_title(logs.node_id);
        let intents = [
            (api::LogIntent::EndUserSupport, Icon::Info),
            (api::LogIntent::NetworkDiag, Icon::Globe),
            (api::LogIntent::CrashLogs, Icon::Alert),
        ];

        html! {
            <div class="modal is-active">
                <div class="modal-background"></div>
                <div class="modal-card is-fullscreen">
                    { ui::modal_head("Logs", &title, self.device_state(logs.node_id).1,
                        link.callback(|_| Msg::CloseLogs)) }
                    <section class="modal-card-body">
                        <div class="app container">
                            if let Some(e) = &self.error {
                                { ui::notification(Icon::Alert, classes!("is-danger", "is-light"), html! { e.clone() },
                                    link.callback(|_| Msg::DismissError)) }
                            }
                            <div class="segmented mb-4">
                                { for intents.into_iter().map(|(intent, glyph)| {
                                    let active = logs.intent == Some(intent);
                                    html! {
                                        <button class={classes!("segment", active.then_some("is-active"))}
                                            disabled={logs.loading}
                                            onclick={link.callback(move |_| Msg::FetchLogs(intent))}>
                                            if active && logs.loading {
                                                <span class="loader"></span>
                                            } else {
                                                { icon(glyph, 16) }
                                            }
                                            <span>{ log_intent_name(intent) }</span>
                                        </button>
                                    }
                                }) }
                            </div>
                            { view_log(logs, link) }
                        </div>
                    </section>
                </div>
            </div>
        }
    }

    /// Full-screen popup with a device's networking.
    pub(crate) fn view_network_modal(&self, link: &Scope<Self>) -> Html {
        let Some(view) = &self.network_view else {
            return html! {};
        };

        network::view_modal(
            view,
            &self.device_title(view.node_id),
            self.device_state(view.node_id).1,
            self.error.as_deref(),
            link,
        )
    }

    /// Whether a device is offline, and the pill its card and popups show:
    /// per its subscription, or until that is live or offline, per the last
    /// sync.
    pub(crate) fn device_state(&self, node_id: u64) -> (bool, Html) {
        let live = self.subs.get(&node_id);
        let recorded = self
            .stored
            .iter()
            .find(|d| d.handle.node_id == node_id)
            .and_then(|d| d.online);
        let offline = match live.map(|sub| sub.conn) {
            Some(SubConn::Live { .. } | SubConn::Refused) => false,
            Some(SubConn::Offline) => true,
            _ => recorded == Some(false),
        };

        let (state, class, why) = match live.map(|sub| sub.conn) {
            Some(SubConn::Live { max_int_secs }) => (
                "Live",
                Some("is-up"),
                format!(
                    "Subscribed: it reports at least every {max_int_secs} s ({} reports so far)",
                    live.map_or(0, |sub| sub.updates)
                ),
            ),
            Some(SubConn::Refused) => (
                "Refused",
                Some("is-warning"),
                format!(
                    "It answers, but refused the subscription ({}); retrying. Refresh reads its \
                     health now",
                    live.map_or("", |sub| sub.refused.as_str())
                ),
            ),
            Some(SubConn::Reconnecting) => (
                "Reconnecting",
                Some("is-warning"),
                "Reconnecting to the server".to_string(),
            ),
            _ if offline => (
                "Offline",
                Some("is-danger"),
                "Not answering; retrying. Refresh checks it now".to_string(),
            ),
            _ => ("Connecting", None, "Subscribing to its health".to_string()),
        };

        (offline, ui::pill(state, class, Some(why)))
    }

    /// The title of a listed device, else its node ID.
    pub(crate) fn device_title(&self, node_id: u64) -> String {
        self.stored
            .iter()
            .find(|d| d.handle.node_id == node_id)
            .map(api::DeviceInfo::title)
            .unwrap_or_else(|| format!("node {}", display::hex_u64(node_id)))
    }
}

/// A card's health: the verdict of its last check and what is most wrong,
/// opening the health popup.
fn view_health_row(d: &api::DeviceInfo, link: &Scope<App>) -> Html {
    let node_id = d.handle.node_id;
    let check = d.health_check.as_ref();
    let text = match check {
        None => "Not checked yet".to_string(),
        Some(check) => check
            .areas
            .iter()
            .flat_map(|area| area.findings.iter())
            .next()
            .map(|finding| finding.text.clone())
            .unwrap_or_else(|| match check.verdict {
                api::HealthVerdict::Unknown => "It reports too little to tell".to_string(),
                _ => "Nothing wrong found".to_string(),
            }),
    };

    html! {
        <button class="device-fabrics device-health"
            title="Its health: signs of crashes, its heap, the stacks of its tasks, its link"
            onclick={link.callback(move |_| Msg::Health(crate::health::HealthMsg::Open(node_id)))}>
            <span class="device-fabrics-label">{ icon(Icon::Pulse, 14) }{ "Health" }</span>
            if let Some(check) = check {
                { crate::health::verdict_pill(check.verdict) }
            }
            <span class="device-health-text">{ text }</span>
            { icon(Icon::ChevronRight, 16) }
        </button>
    }
}

/// Whether the last health check of `d` found signs of a crash.
fn crash_signs(d: &api::DeviceInfo) -> bool {
    d.health_check
        .as_ref()
        .is_some_and(|check| check.crash_signs)
}

/// Whether we are registered for the Check-Ins of `d`, as a switch: for a
/// device that can idle long and check in.
fn view_check_ins(d: &api::DeviceInfo, disabled: bool, link: &Scope<App>) -> Html {
    let capable = d
        .details
        .icd
        .as_ref()
        .is_some_and(|icd| icd.long_idle && icd.check_in);
    if !capable && !d.check_ins {
        return html! {};
    }

    let node_id = d.handle.node_id;
    let register = !d.check_ins;
    let text = if d.check_ins {
        "On: it sleeps long, and checks in with us when it wakes."
    } else {
        "Off: it idles short, reachable within seconds. On, it sleeps long."
    };

    html! {
        <label class="switch-row device-check-ins">
            <input type="checkbox" class="switch" checked={d.check_ins} {disabled}
                onchange={link.callback(move |_| Msg::CheckIns(node_id, register))} />
            <span>
                <span class="switch-title">{ "Check-Ins" }</span>
                <span class="switch-text">{ text }</span>
            </span>
        </label>
    }
}

/// How often `d` wakes up on its own, if it says: ` (every 5m)`.
fn wakes_every(d: &api::DeviceInfo) -> String {
    d.details
        .icd
        .as_ref()
        .and_then(|icd| icd.idle_mode_secs)
        .map(|secs| format!(" (every {})", display::short_duration(secs.into())))
        .unwrap_or_default()
}

/// How a user wakes `d` up now, as it says.
fn wake_hint(d: &api::DeviceInfo) -> Option<String> {
    d.details.icd.as_ref().and_then(|icd| icd.wake_hint())
}

/// The filter for devices that sleep as `d` does.
fn sleep_term(d: &api::DeviceInfo) -> String {
    match d.details.icd.as_ref().and_then(|icd| icd.mode) {
        Some(api::IcdMode::Lit) => "icd:lit".into(),
        Some(api::IcdMode::Sit) => "icd:sit".into(),
        None => "is:sleepy".into(),
    }
}

/// A retrieved log: its text, or its size if it is binary, with a download.
fn view_log(logs: &LogsView, link: &Scope<App>) -> Html {
    use base64::Engine as _;

    let (Some(intent), Some(data)) = (logs.intent, &logs.data) else {
        return if logs.loading {
            html! {
                <div class="empty-state">
                    <span class="loader is-large"></span>
                    <p class="empty-state-text">{ "Retrieving the log… A large one takes a while." }</p>
                </div>
            }
        } else {
            ui::empty_state(
                Icon::Logs,
                "Pick a log",
                "The device sends the one picked: its end-user support, network diagnostics or crash log.",
                html! {},
            )
        };
    };

    // Not the crash log: a device may delete it once it is retrieved.
    let refresh = if intent == api::LogIntent::CrashLogs {
        html! {}
    } else {
        html! {
            <button class={classes!("button", "is-small", "is-soft", logs.loading.then_some("is-loading"))}
                title="Retrieve it again" disabled={logs.loading}
                onclick={link.callback(move |_| Msg::FetchLogs(intent))}>
                <span class="icon is-small">{ icon(Icon::Refresh, 16) }</span>
                <span>{ "Refresh" }</span>
            </button>
        }
    };

    let log = base64::engine::general_purpose::STANDARD
        .decode(data)
        .unwrap_or_default();
    if log.is_empty() {
        return ui::empty_state(
            Icon::CheckCircle,
            "Nothing logged",
            &format!(
                "The device has no {} log.",
                log_intent_name(intent).to_lowercase()
            ),
            refresh,
        );
    }

    let size = log.len();
    let file_name = format!("node-{:016x}-{}.log", logs.node_id, log_intent_file(intent));
    let (meta, body) = match String::from_utf8(log) {
        Ok(text) => {
            let lines = text.lines().count();
            (
                format!(
                    "{} · {lines} line{}",
                    display::bytes(size as u64),
                    if lines == 1 { "" } else { "s" }
                ),
                html! {
                    <pre class="log-text">
                        { for text.lines().map(|line| html! { <span class="log-line">{ line.to_string() }</span> }) }
                    </pre>
                },
            )
        }
        Err(_) => (
            format!("{} of binary data", display::bytes(size as u64)),
            html! {
                <div class="log-binary">
                    { icon(Icon::Chip, 22) }
                    <span>{ "Binary data: download it to inspect." }</span>
                </div>
            },
        ),
    };

    html! {
        <div class="log-viewer">
            <div class="log-toolbar">
                <div class="log-title">
                    { icon(Icon::Logs, 16) }
                    <span>{ format!("{} log", log_intent_name(intent)) }</span>
                    <span class="log-meta">{ meta }</span>
                </div>
                <div class="log-actions">
                    { refresh }
                    <a class="button is-small is-link is-light" download={file_name}
                        href={format!("data:application/octet-stream;base64,{data}")}>
                        <span class="icon is-small">{ icon(Icon::Download, 16) }</span>
                        <span>{ "Download" }</span>
                    </a>
                </div>
            </div>
            { body }
        </div>
    }
}

/// A device on other controllers' fabrics: who has it, as far as our devices
/// tell, its address and its fabrics.
fn view_advertised_device(d: &api::AdvertisedDevice) -> Html {
    let mut owners: Vec<String> = d
        .fabrics
        .iter()
        .map(|f| match f.vendor_id {
            Some(vid) => display::vendor_label(vid, None),
            None => "An unknown controller".into(),
        })
        .collect();
    owners.dedup();

    let address = d.addresses.first().cloned().unwrap_or_default();
    let more = d.addresses.len().saturating_sub(1);

    html! {
        <article class="advertised-card">
            <span class="tile-icon is-other">{ icon(Icon::Chip, 20) }</span>
            <div class="advertised-body">
                <p class="advertised-who">{ owners.join(", ") }</p>
                <p class="advertised-addr mono" title={d.addresses.join("\n")}>
                    { address }
                    if more > 0 {
                        <span class="advertised-more">{ format!(" +{more}") }</span>
                    }
                </p>
                <ul class="advertised-fabrics">
                    { for d.fabrics.iter().map(|f| html! {
                        <li>
                            <span class="mono">{ format!("{:016X}", f.compressed_fabric_id) }</span>
                            { format!(" · node {}", display::hex_u64(f.node_id)) }
                            if let Some(label) = &f.label {
                                { format!(" · “{label}”") }
                            }
                        </li>
                    }) }
                </ul>
            </div>
        </article>
    }
}
