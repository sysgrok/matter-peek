//! The controller's own node: what devices reach on it.
//!
//! One responder serves all of it: on endpoint 0 the OTA Provider cluster and
//! the Time Synchronization cluster (our clock, which devices take their time
//! from), BDX (the OTA images devices download, and the diagnostic logs they
//! push, which [`LogUploads`] routes to their requests), the reports of our
//! health subscriptions, which [`Reports`] routes to them, the Check-Ins of the
//! devices that sleep, and
//! CASE, for devices that open a session to us (a time sync client does). A single responder matters: several would race
//! for the same inbound exchanges. Each of its handlers is a task of its own.

use core::future::Future;
use core::num::NonZeroU8;

use alloc::boxed::Box;
use alloc::vec::Vec;

use log::{error, info};

use rs_matter::acl::{AclEntry, AuthMode, Target};
use rs_matter::bdx::{Bdx, ChainedBdxHandler, PROTO_ID_BDX};
use rs_matter::crypto::Crypto;
use rs_matter::dm::clusters::desc::{self, ClusterHandler as _, DescHandler};
use rs_matter::dm::clusters::ota_prov::{
    self, OtaBdxHandler, OtaImages, OtaImagesRegistry, OtaProviderHandler,
};
use rs_matter::dm::clusters::ota_req;
use rs_matter::dm::clusters::time_sync::{
    self, GranularityEnum, TimeGranularity, TimeSource, TimeSourceEnum, TimeSyncHandler,
};
use rs_matter::dm::devices::DEV_TYPE_OTA_PROVIDER;
use rs_matter::dm::endpoints::ROOT_ENDPOINT_ID;
use rs_matter::dm::{
    Async, AttrChangeNotifier, Cluster, Dataver, EmptyHandler, Endpoint, Node, Privilege,
};
use rs_matter::error::Error;
use rs_matter::im::{InteractionModel, InteractionModelState};
use rs_matter::persist::{DummyKvBlobStore, KvBlobStore};
use rs_matter::respond::{ChainedExchangeHandler, Responder};
use rs_matter::sc::{SecureChannel, PROTO_ID_SECURE_CHANNEL};
use rs_matter::transport::MatterBuffers;
use rs_matter::utils::sync::{MaybeSend, MaybeSendSync};
use rs_matter::utils::timers::{Duration, Timer};
use rs_matter::{clusters, devices, with, Matter};

use crate::icd::CheckInReceiver;
use crate::logs::LogUploads;
use crate::persist::ControllerStore;
use crate::service::{Runner, Task};
use crate::subscribe::Reports;
use crate::time;

/// The OTA Provider cluster, with its mandatory attributes.
const OTA_PROVIDER_CLUSTER: Cluster<'static> = ota_prov::FULL_CLUSTER.with_attrs(with!(required));
/// The Time Synchronization cluster, with no features: our clock.
const TIME_SYNC_CLUSTER: Cluster<'static> = time_sync::cluster::<0>();

/// How many exchanges our node handles at once.
const HANDLERS: usize = 32;

/// How often our clock is checked against the host's.
const CLOCK_CHECK_SECS: u64 = 30;
/// How far our clock may drift from the host's, in microseconds: the host's
/// can jump (set by hand, NTP stepping it, a suspend).
const MAX_CLOCK_DRIFT_US: u64 = 50_000;

/// The node: endpoint 0, an OTA Provider that announces itself to requestors,
/// and a time source.
const NODE: Node<'static> = Node {
    endpoints: &[Endpoint {
        id: ROOT_ENDPOINT_ID,
        device_types: devices!(DEV_TYPE_OTA_PROVIDER),
        clusters: clusters!(
            DescHandler::CLUSTER,
            OTA_PROVIDER_CLUSTER,
            TIME_SYNC_CLUSTER
        ),
        client_clusters: &[ota_req::FULL_CLUSTER.id],
        unique_id: None,
        semantic_tags: &[],
    }],
};

/// Serve the controller's node: the OTA Provider of `ota`, our clock and the
/// subscription `reports`; pushed logs go to `logs`, the Check-Ins to
/// `check_ins`. `runner` runs its handlers, each as a task of its own, with
/// `tasks` and `main`, until `main` or a task ends.
#[allow(clippy::too_many_arguments)]
pub fn run<'a, C, P, R>(
    matter: &'a Matter<'a>,
    crypto: C,
    reports: &'a Reports,
    ota: &'a P,
    logs: &'a LogUploads,
    check_ins: &'a async_channel::Sender<Vec<u8>>,
    runner: R,
    tasks: Vec<Task<'a>>,
    main: impl Future<Output = ()> + 'a,
) -> Result<(), Error>
where
    C: Crypto + Copy + 'a,
    P: OtaImagesRegistry + OtaImages + MaybeSendSync,
    R: Runner,
{
    let mut rand = crypto.weak_rand()?;

    let handler = EmptyHandler
        .chain(
            |e, c| e == ROOT_ENDPOINT_ID && c == DescHandler::CLUSTER.id,
            Async(desc::HandlerAdaptor(DescHandler::new(Dataver::new_rand(
                &mut rand,
            )))),
        )
        .chain(
            |e, c| e == ROOT_ENDPOINT_ID && c == OTA_PROVIDER_CLUSTER.id,
            OtaProviderHandler::new(Dataver::new_rand(&mut rand), matter, ota).adapt(),
        )
        .chain(
            |e, c| e == ROOT_ENDPOINT_ID && c == TIME_SYNC_CLUSTER.id,
            Async(TimeSyncHandler::new(Dataver::new_rand(&mut rand), matter).adapt()),
        );

    // Two for each handler, and one for the subscription reports
    let buffers: MatterBuffers<{ 2 * HANDLERS + 1 }> = MatterBuffers::new();
    let state: InteractionModelState<3, 1024> = InteractionModelState::new();
    let kv = matter.kv(DummyKvBlobStore);

    let im = InteractionModel::new_with_reports(
        matter,
        crypto,
        &buffers,
        (NODE, handler),
        &kv,
        reports,
        &state,
    );

    let handler = ChainedExchangeHandler::new(
        PROTO_ID_SECURE_CHANNEL,
        SecureChannel::new_with_handler(matter, crypto, &im, CheckInReceiver(check_ins)),
        ChainedExchangeHandler::new(
            PROTO_ID_BDX,
            Bdx::new(ChainedBdxHandler::new(
                OtaBdxHandler::new(MatterBuffers::<2>::new(), ota),
                logs,
            )),
            &im,
        ),
    );

    let responder = Responder::new("matter-peek", handler, matter, 0);

    let mut tasks: Vec<Task<'_>> = tasks;
    for id in 0..HANDLERS {
        let responder = &responder;
        tasks.push(Box::pin(async move {
            if let Err(e) = responder.handle(id).await {
                error!("node: handler {id} exited: {e:?}");
            }
        }));
    }
    let im = &im;
    tasks.push(Box::pin(
        async move { match keep_time(matter, im).await {} },
    ));

    runner.run(tasks, main);

    Ok(())
}

/// Keep our clock, which devices read, on the host's: set it when it drifts
/// or the host's accuracy changes.
async fn keep_time<N: AttrChangeNotifier>(
    matter: &Matter<'_>,
    notify: &N,
) -> core::convert::Infallible {
    let mut served = None;

    loop {
        if let Some(now) = time::host_time() {
            let quality = now.quality();

            matter.with_state(|state| {
                let drift = state
                    .rtc
                    .utc_time()
                    .reliable()
                    .map(|ours| ours.abs_diff(now.utc_us));

                if served != Some(quality) || drift.is_none_or(|drift| drift > MAX_CLOCK_DRIFT_US) {
                    // The clock reports one step below what it is given.
                    let (granularity, source) = quality;
                    state.rtc.set_utc_time(
                        now.utc_us,
                        finer(granularity),
                        clock_source(source),
                        notify,
                    );
                }
            });

            if served != Some(quality) {
                info!("node: serving our clock, {quality:?}");
                served = Some(quality);
            }
        }

        Timer::after(Duration::from_secs(CLOCK_CHECK_SECS)).await;
    }
}

/// One step finer than `granularity`.
fn finer(granularity: GranularityEnum) -> TimeGranularity {
    match granularity {
        GranularityEnum::NoTimeGranularity => TimeGranularity::Minutes,
        GranularityEnum::MinutesGranularity => TimeGranularity::Seconds,
        GranularityEnum::SecondsGranularity => TimeGranularity::Milliseconds,
        _ => TimeGranularity::Microseconds,
    }
}

/// `source` as our clock takes it, for the sources `HostTime::quality` reports.
fn clock_source(source: TimeSourceEnum) -> TimeSource {
    match source {
        TimeSourceEnum::NonMatterSNTP => TimeSource::NonMatterSNTP,
        _ => TimeSource::Unknown,
    }
}

/// Let the devices on fabric `fab_idx` use our node: Operate on our OTA
/// Provider cluster, View on our Time Synchronization cluster. An ACL entry for
/// any CASE peer each, added (and the fabric persisted) unless there already is
/// one.
pub fn allow_devices<S: KvBlobStore + MaybeSend>(
    matter: &Matter<'_>,
    store: &ControllerStore<'_, S>,
    fab_idx: NonZeroU8,
) -> Result<(), Error> {
    let grants = [
        (Privilege::OPERATE, OTA_PROVIDER_CLUSTER.id),
        (Privilege::VIEW, TIME_SYNC_CLUSTER.id),
    ];

    matter.with_state(|state| {
        let fabric = state.fabrics.fabric_mut(fab_idx)?;
        let mut added = false;

        for (privilege, cluster) in grants {
            let target = Target::new(Some(ROOT_ENDPOINT_ID), Some(cluster), None);

            let present = fabric.acl_iter().any(|entry| {
                entry
                    .targets()
                    .into_option()
                    .is_some_and(|targets| targets.contains(&target))
            });

            if !present {
                let mut entry = AclEntry::new(None, privilege, AuthMode::Case);
                entry.add_target(target)?;
                fabric.acl_add(entry)?;
                added = true;
            }
        }

        if added {
            store.save_fabric(fabric)
        } else {
            Ok(())
        }
    })
}
