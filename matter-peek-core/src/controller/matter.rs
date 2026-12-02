//! [`Controller`]: the Matter operations the service builds on (commission,
//! discover, read and follow health, retrieve logs, identify, decommission, OTA),
//! over a borrowed rs-matter stack.

use core::future::Future;
use core::net::SocketAddr;
use core::num::NonZeroU8;
use core::pin::pin;

use log::{error, info};

use rs_matter::cert::gen::VALID_FOREVER;
use rs_matter::cert::{MAX_CERT_TLV_AND_ASN1_LEN, MAX_CERT_TLV_LEN};
use rs_matter::crypto::{Crypto, Rng as _};
use rs_matter::error::{Error, ErrorCode};
use rs_matter::onboard::{self, CommissionHooks, CommissionOptions, Commissioner};
use rs_matter::transport::network::Address;
use rs_matter::transport::session::Session;
use rs_matter::utils::futures::{select, Either};
use rs_matter::utils::sync::{MaybeSend, Notification};
use rs_matter::utils::timers::{Duration, Timer};
use rs_matter::Matter;

use rs_matter::dm::clusters::decl::administrator_commissioning::{
    self, AdministratorCommissioningAttrResponses as _,
};
use rs_matter::dm::clusters::decl::identify::IdentifyClient as _;
use rs_matter::dm::clusters::decl::operational_credentials::{
    self, OperationalCredentialsAttrReads as _, OperationalCredentialsAttrResponses as _,
    OperationalCredentialsClient as _,
};
use rs_matter::dm::clusters::ota_req::UpdateStateEnum;
use rs_matter::im::{AttrPath, GenericPath, ImClient as _};
use rs_matter::sc::ExchangeInitiator as _;
use rs_matter::tlv::Nullable;
use rs_matter::transport::exchange::Exchange;
use rs_matter::transport::network::mdns::CommissionableFilter;

use crate::api::{CancelSignal, CommissionListener, CommissionStep, StepStatus};
use crate::health::HealthRead;
use crate::model::{CommissionOutcome, DeviceHandle, DeviceHealth, DiagSet, LogIntent};

extern crate alloc;
use alloc::vec::Vec;

/// Per-phase (PASE / CASE) timeout for a commission. Kept short so a commission
/// against an unreachable device fails — and thus becomes retryable / the UI
/// recovers — promptly, rather than holding the service for a minute. A
/// reachable device commissions in well under a second; even a slow LAN is
/// comfortably inside this. (Cancellation proper is cooperative at phase
/// boundaries; this bounds the one phase a cancel can't reach into.)
const COMMISSION_TIMEOUT_SECS: u64 = 20;

/// Per-fabric identity the controller installs on a device.
///
/// The conventional chip-tool admin values by default.
#[derive(Debug, Clone, Copy)]
pub struct FabricIdentity {
    pub fabric_id: u64,
    pub controller_node_id: u64,
    pub admin_vendor_id: u16,
}

impl Default for FabricIdentity {
    fn default() -> Self {
        // chip-tool's conventional admin NodeID + test vendor — matches what
        // `chip-all-clusters-app` expects on the device-side ACL.
        Self {
            fabric_id: 1,
            controller_node_id: 112233,
            admin_vendor_id: 0xFFF1,
        }
    }
}

/// The controller facade. Holds the borrowed `rs-matter` stack + crypto backend;
/// the caller owns lifetimes and the transport pump (see the `cli` crate for the
/// wiring).
pub struct Controller<'a, C: Crypto> {
    matter: &'a Matter<'a>,
    crypto: &'a C,
}

impl<'a, C: Crypto> Controller<'a, C> {
    pub const fn new(matter: &'a Matter<'a>, crypto: &'a C) -> Self {
        Self { matter, crypto }
    }

    /// Commission the device at `peer_addr` using `passcode`, assigning it
    /// `device_node_id` on the controller fabric `controller_fab_idx`, signing
    /// the device NOC with `ca`.
    ///
    /// The controller fabric + CA must already exist (via
    /// [`ControllerCa::bootstrap`](crate::ca::ControllerCa::bootstrap), once).
    /// This drives
    /// [`Commissioner::commission`] (phase 1, over PASE) and
    /// [`Commissioner::complete_via_case`] (phase 2, over CASE).
    ///
    /// `peer_addr` addresses phase 1 only. Phase 2 reaches the device through its
    /// *operational* identity, which rs-matter resolves from `(fabric, node-id)`
    /// over mDNS — so an mDNS backend must be running concurrently (see
    /// [`crate::mdns`]), even when
    /// `peer_addr` was supplied by hand and no discovery was needed.
    ///
    /// `progress` follows the steps, and can cancel the commission until the
    /// device completes it: the device is then rolled back (its fail-safe
    /// disarmed), and this returns [`CommissionFlow::Cancelled`].
    #[allow(clippy::too_many_arguments)]
    pub async fn commission(
        &self,
        ca: &crate::ca::ControllerCa,
        controller_fab_idx: NonZeroU8,
        peer_addr: SocketAddr,
        passcode: u32,
        device_node_id: u64,
        live_node_ids: &[u64],
        progress: &Progress<'_>,
    ) -> Result<CommissionFlow, Error> {
        let crypto = self.crypto;
        let matter = self.matter;

        if progress.is_cancelled() {
            return Ok(CommissionFlow::Cancelled);
        }

        // Start without any CASE session to the NodeID we are about to assign. NodeIDs
        // are reused - after a decommission empties the store, the next device
        // gets the same base ID - so a CASE session left over from the previous
        // occupant matches `(fabric, node)` exactly, and phase 2 resumes it
        // instead of running CASE. It then burns a full MRP timeout before
        // `complete_via_case` retries (and fails outright where it is given a
        // single attempt). Dropping it here is safe: `device_node_id` is freshly
        // allocated, so no live device can hold it, and no exchange is in flight.
        let dropped = remove_sessions(matter, |sess| {
            sess.is_encrypted()
                && sess.get_local_fabric_idx() == controller_fab_idx.get()
                && sess.get_peer_node_id() == Some(device_node_id)
        });
        if dropped > 0 {
            info!("dropped {dropped} stale CASE session(s) for node 0x{device_node_id:016X}");
        }

        // NocGenerator backed by the controller CA — signs the *device* NOC
        // during commissioning. Serial is derived from the NodeID internally.
        let mut noc_buf = [0u8; MAX_CERT_TLV_AND_ASN1_LEN];
        let mut noc_generator = ca.noc_generator(&mut noc_buf)?;

        // Scratch buffer for the Commissioner (stages RCAC/ICAC across the
        // async on-wire calls). See `Commissioner::new` for the size rule.
        let mut commissioner_buf = [0u8; MAX_CERT_TLV_LEN];
        let mut commissioner = Commissioner::new(
            matter,
            crypto,
            controller_fab_idx,
            &mut noc_generator,
            &mut commissioner_buf,
        );

        let opts = CommissionOptions {
            // chip-all-clusters-app ships the canonical test DAC; skip DCL
            // verification until real DAC verification lands.
            allow_test_attestation: true,
            ..CommissionOptions::default()
        };

        // One PASE session for the orphan sweep and the commission: while the
        // device holds it, it accepts no other.
        progress.report(CommissionStep::Pase);
        let pase = Exchange::establish_pase(matter, crypto, Address::Udp(peer_addr), passcode);
        let pase_session_id = match with_timeout(progress.cancellable(pase), "PASE").await {
            Err(e) if e.code() == ErrorCode::Cancelled => return Ok(CommissionFlow::Cancelled),
            result => result?,
        };

        // Reclaim any fabric slot we leaked on this device in a previous run
        // (commissioned, then crashed before RemoveFabric). Best-effort, before
        // AddNOC — so a device whose fabric table is full of our orphans doesn't
        // reject the new commission with `TableFull`.
        progress.report(CommissionStep::OrphanSweep);
        let sweep =
            self.sweep_orphaned_fabrics(ca, controller_fab_idx, pase_session_id, live_node_ids);
        let window_opener = match with_timeout(progress.cancellable(sweep), "orphan-sweep").await {
            Ok((reclaimed, opener)) => {
                if reclaimed > 0 {
                    info!("orphaned-fabric sweep: reclaimed {reclaimed} stale fabric slot(s)");
                }
                opener
            }
            Err(e) if e.code() == ErrorCode::Cancelled => {
                commissioner.end_pase(pase_session_id);
                return Ok(CommissionFlow::Cancelled);
            }
            Err(e) => {
                info!("orphaned-fabric sweep skipped (non-fatal): {e:?}");
                None
            }
        };

        info!("=== Commissioner::commission_over_pase (phase 1 — PASE) ===");

        // Phase 1 — ArmFailSafe → ... → AddNOC, over PASE.
        let phase1 = with_timeout(
            commissioner.commission_over_pase(
                pase_session_id,
                &opts,
                device_node_id,
                VALID_FOREVER,
                progress,
            ),
            "commission()",
        )
        .await;
        let phase1 = match phase1 {
            Ok(phase1) => phase1,
            Err(e) if e.code() == ErrorCode::Cancelled => return Ok(CommissionFlow::Cancelled),
            Err(e) => {
                // A timeout drops the commission before it rolls the device back
                // itself. After its own failure the session is gone already, and
                // this does nothing.
                let _ = commissioner.disarm_fail_safe(pase_session_id).await;
                commissioner.end_pase(pase_session_id);
                return Err(e);
            }
        };
        info!(
            "phase 1 ok: device_fabric_index={}, device_node_id=0x{:016X}",
            phase1.fabric_index, phase1.device_node_id,
        );

        // Phase 2 — CASE + CommissioningComplete.
        info!("=== complete_via_case (phase 2 — CASE) ===");
        let phase2 = with_timeout(
            commissioner.complete_via_case(&phase1, progress),
            "complete_via_case()",
        )
        .await;
        match phase2 {
            Ok(()) => {}
            Err(e) if e.code() == ErrorCode::Cancelled => return Ok(CommissionFlow::Cancelled),
            Err(e) => {
                // A timeout drops it before it ends the PASE session itself.
                commissioner.end_pase(phase1.pase_session_id);
                return Err(e);
            }
        }
        info!("phase 2 ok: CASE established, CommissioningComplete acknowledged");

        Ok(CommissionFlow::Done(CommissionOutcome {
            handle: DeviceHandle {
                fabric_index: controller_fab_idx,
                node_id: phase1.device_node_id,
            },
            window_opener,
        }))
    }

    /// Remove any fabric the device still holds that belongs to **us** — i.e.
    /// orphans from a previous run that commissioned this device but crashed
    /// before `RemoveFabric`. Runs over the **PASE** window (no fabric of ours is
    /// needed yet), the canonical Matter re-commissioning cleanup.
    ///
    /// "Ours" = the device's `FabricDescriptor.root_public_key` equals our RCAC
    /// public key **and** its `fabric_id` equals ours (belt-and-suspenders). A
    /// non-fabric-filtered read returns every fabric on the device, so we can see
    /// them all over PASE.
    ///
    /// **`live_node_ids` are not orphans.** A fabric of ours whose
    /// `FabricDescriptor.node_id` (the NodeID *this device* uses on that fabric)
    /// still has a record in our store is the device's *current* commissioning,
    /// not a leak. Sweeping it would decommission the very device the caller is
    /// re-commissioning — and since `RemoveFabric` of a device's last fabric
    /// makes it drop its Matter state (typically closing the commissioning
    /// window), the commission that follows would then fail, leaving the device
    /// removed instead of re-commissioned. So those indices are skipped.
    ///
    /// Best-effort and non-destructive to *other* admins: only our own fabrics
    /// match. Returns the count removed, and the device's index of the fabric
    /// whose administrator opened the commissioning window (`AdminFabricIndex`,
    /// read along with the fabrics). Errors are surfaced to the caller, which
    /// treats the whole sweep as optional (a device with no orphans, or one that
    /// refuses the read, just proceeds to normal commissioning).
    async fn sweep_orphaned_fabrics(
        &self,
        ca: &crate::ca::ControllerCa,
        controller_fab_idx: NonZeroU8,
        pase_session_id: u32,
        live_node_ids: &[u64],
    ) -> Result<(usize, Option<u8>), Error> {
        const ROOT_ENDPOINT: rs_matter::dm::EndptId = 0;

        let our_rcac_pubkey = ca.rcac_public_key()?;
        let our_fabric_id = self.matter.with_state(|state| {
            Ok::<_, Error>(state.fabrics.fabric(controller_fab_idx)?.fabric_id())
        })?;

        // Read the full Fabrics list (non-fabric-filtered) over PASE and collect
        // the fabric indices whose root pubkey + fabric_id match ours. We copy
        // the small set of indices out of the borrowed response before it drops.
        // The window's opener comes along.
        let paths = [
            AttrPath::from_gp(&GenericPath::new(
                Some(ROOT_ENDPOINT),
                Some(operational_credentials::FULL_CLUSTER.id),
                Some(operational_credentials::AttributeId::Fabrics as _),
            )),
            AttrPath::from_gp(&GenericPath::new(
                Some(ROOT_ENDPOINT),
                Some(administrator_commissioning::FULL_CLUSTER.id),
                Some(administrator_commissioning::AttributeId::AdminFabricIndex as _),
            )),
        ];
        let exchange =
            Exchange::initiate_for_session(self.matter.transport(), self.crypto, pase_session_id)?;
        let mut chunk = exchange
            .read_with(|msg| {
                Ok(msg
                    .attr_requests_from(&paths)?
                    .fabric_filtered(false)?
                    .end()?)
            })
            .await?;

        let mut ours: Vec<u8> = Vec::new();
        let mut opener = None;
        {
            let resp = chunk.response()?;
            if let Some((_, Ok(index))) = resp
                .administrator_commissioning_read_resp()
                .admin_fabric_index()
                .next()
            {
                opener = Nullable::into_option(index);
            }
            for (_endpoint, result) in resp.operational_credentials_read_resp().fabrics() {
                let list = result?;
                for fabric in &list {
                    let fabric = fabric?;
                    // `root_public_key` is a TLV octet string (`Octets`, derefs to
                    // `[u8]`); `node_id` is the NodeID the *device* holds on that
                    // fabric; `fabric_index` is the optional ctx-254 field.
                    let device_node_id = fabric.node_id()?;
                    let verdict = classify_fabric(
                        &fabric.root_public_key()?,
                        fabric.fabric_id()?,
                        device_node_id,
                        our_rcac_pubkey.as_slice(),
                        our_fabric_id,
                        live_node_ids,
                    );
                    match verdict {
                        FabricVerdict::NotOurs => {}
                        FabricVerdict::Live => info!(
                            "orphaned-fabric sweep: keeping our live fabric for node 0x{device_node_id:016X} (not an orphan)"
                        ),
                        FabricVerdict::Orphan => {
                            if let Some(idx) = fabric.fabric_index()? {
                                ours.push(idx);
                            }
                        }
                    }
                }
            }
        }
        while let Some(next) = chunk.complete().await? {
            chunk = next;
        }

        if ours.is_empty() {
            return Ok((0, opener));
        }
        info!(
            "orphaned-fabric sweep: {} fabric(s) on device belong to us {:?}",
            ours.len(),
            ours
        );

        // Remove each — one PASE exchange per RemoveFabric (mirrors how the
        // Commissioner opens a fresh PASE exchange per step on the same session).
        let mut removed = 0usize;
        for idx in ours {
            let exchange = Exchange::initiate_for_session(
                self.matter.transport(),
                self.crypto,
                pase_session_id,
            )?;
            match exchange
                .operational_credentials()
                .remove_fabric(ROOT_ENDPOINT, |req| req.fabric_index(idx)?.end())
                .await
            {
                Ok(handle) => {
                    handle.complete().await?;
                    info!("orphaned-fabric sweep: removed our stale fabric index {idx}");
                    removed += 1;
                }
                Err(e) => {
                    // Don't abort the whole sweep on one failure — keep reclaiming.
                    error!("orphaned-fabric sweep: RemoveFabric({idx}) failed: {e:?}");
                }
            }
        }

        Ok((removed, opener))
    }

    /// Discover up to `max` commissionable devices matching `filter`, for a
    /// pick-list. Assumes the caller runs the mDNS backend (see
    /// [`crate::mdns`]), so it only places browse requests.
    pub async fn discover_all(
        &self,
        filter: &CommissionableFilter,
        max: u8,
        window_ms: Option<u32>,
    ) -> Vec<crate::discovery::DiscoveredDevice> {
        crate::discovery::discover_all_with_running_backend(self.matter, filter, max, window_ms)
            .await
    }

    /// The address of the device in commissioning mode that advertises IPv6
    /// address `ip`, as this host reaches it. Assumes the caller runs the mDNS
    /// backend.
    pub async fn find_commissionable(&self, ip: core::net::Ipv6Addr) -> Option<SocketAddr> {
        crate::discovery::find_commissionable_with_running_backend(self.matter, ip).await
    }

    /// The devices advertising on our fabric `fab_idx`: those holding it that
    /// are reachable, by node ID. Assumes the caller runs the mDNS backend (see
    /// [`Self::discover_all`]).
    pub async fn browse_fabric(&self, fab_idx: NonZeroU8) -> Result<Vec<u64>, Error> {
        crate::discovery::browse_fabric_with_running_backend(self.matter, fab_idx, None).await
    }

    /// The nodes advertising on any fabric, ours or not: their compressed
    /// fabric IDs and node IDs.
    pub async fn browse_operational(&self) -> Result<Vec<(u64, u64)>, Error> {
        crate::discovery::browse_operational_with_running_backend(self.matter, None, None).await
    }

    /// The addresses of node `node_id` of the fabric with
    /// `compressed_fabric_id`, ours or not, best first.
    pub async fn resolve_operational(
        &self,
        compressed_fabric_id: u64,
        node_id: u64,
    ) -> Result<Vec<Address>, Error> {
        let addrs = self
            .matter
            .transport()
            .resolve_operational_addrs(compressed_fabric_id, node_id)
            .await?;

        Ok(addrs.iter().copied().collect())
    }

    /// Read a device's networking: its interfaces, the networks it knows, and
    /// the diagnostics of its network.
    pub async fn read_network(&self, dev: DeviceHandle) -> Result<crate::api::NetworkInfo, Error> {
        crate::network::read_network(self.matter, self.crypto, dev.fabric_index, dev.node_id).await
    }

    /// Read what a health check of a device judges.
    pub async fn read_health_check(&self, dev: DeviceHandle) -> Result<HealthRead, Error> {
        crate::diagnostics::read_check(self.matter, self.crypto, dev.fabric_index, dev.node_id)
            .await
    }

    /// Read a diagnostic health snapshot from a previously-commissioned device
    /// over a fresh CASE session. `dev` carries the `(fabric_index, node_id)`
    /// returned by [`Self::commission`] — that's all that's needed to re-address
    /// the device on our fabric.
    pub async fn read_health(
        &self,
        dev: DeviceHandle,
        which: DiagSet,
    ) -> Result<DeviceHealth, Error> {
        // `self.crypto: &C` is `Copy` and impls `Crypto` (blanket `impl Crypto
        // for &T`), so each per-attribute exchange gets its own crypto handle.
        crate::diagnostics::read_health(
            self.matter,
            self.crypto,
            dev.fabric_index,
            dev.node_id,
            which,
        )
        .await
    }

    /// Follow `dev`'s health, and as much of its data model as `scope` says,
    /// over a subscription that re-establishes itself; see
    /// [`crate::subscribe::subscribe`].
    #[allow(clippy::too_many_arguments)]
    pub async fn subscribe(
        &self,
        reports: &crate::subscribe::Reports,
        gate: &crate::subscribe::Gate,
        dev: DeviceHandle,
        thread: bool,
        which: DiagSet,
        scope: &crate::subscribe::Scope,
        retry: &Notification,
        sleepy: &crate::subscribe::Sleepy,
        on_update: impl FnMut(DeviceHealth),
        on_model: impl FnMut(crate::subscribe::ModelUpdate, bool),
        on_state: impl FnMut(crate::subscribe::SubState),
    ) -> Result<(), Error> {
        crate::subscribe::subscribe(
            self.matter,
            self.crypto,
            reports,
            gate,
            dev,
            thread,
            which,
            scope,
            retry,
            sleepy,
            on_update,
            on_model,
            on_state,
        )
        .await
    }

    /// Serve what devices reach on us: the OTA Provider of `ota`, the reports of
    /// the subscriptions using `reports`, the logs they push, to `logs`, and the
    /// Check-Ins, to `check_ins`; with `runner`, beside `tasks` and `main`. See
    /// [`crate::node::run`].
    #[allow(clippy::too_many_arguments)]
    pub fn run_node<'r, P, R>(
        &'r self,
        reports: &'r crate::subscribe::Reports,
        ota: &'r P,
        logs: &'r crate::logs::LogUploads,
        check_ins: &'r async_channel::Sender<Vec<u8>>,
        runner: R,
        tasks: Vec<crate::service::Task<'r>>,
        main: impl core::future::Future<Output = ()> + 'r,
    ) -> Result<(), Error>
    where
        P: rs_matter::dm::clusters::ota_prov::OtaImagesRegistry
            + rs_matter::dm::clusters::ota_prov::OtaImages
            + rs_matter::utils::sync::MaybeSendSync,
        R: crate::service::Runner,
    {
        crate::node::run(
            self.matter,
            self.crypto,
            reports,
            ota,
            logs,
            check_ins,
            runner,
            tasks,
            main,
        )
    }

    /// Announce us to the device as its OTA Provider, with an update for it: it
    /// then asks us for the update it is allowed (see
    /// [`OtaProvider::allow`](crate::ota::OtaProvider::allow)).
    pub async fn announce_ota_provider(&self, dev: DeviceHandle) -> Result<(), Error> {
        crate::ota::announce(self.matter, self.crypto, dev.fabric_index, dev.node_id).await
    }

    /// Read what the device's OTA Requestor does about an update; `None` if it
    /// has none.
    pub async fn read_ota_update_state(
        &self,
        dev: DeviceHandle,
    ) -> Result<Option<UpdateStateEnum>, Error> {
        crate::ota::update_state(self.matter, self.crypto, dev.fabric_index, dev.node_id).await
    }

    /// Open an enhanced commissioning window on the device for `timeout_secs`.
    pub async fn open_window(
        &self,
        dev: DeviceHandle,
        timeout_secs: u16,
    ) -> Result<crate::window::WindowCode, Error> {
        crate::window::open(
            self.matter,
            self.crypto,
            dev.fabric_index,
            dev.node_id,
            timeout_secs,
        )
        .await
    }

    /// Close the device's commissioning window.
    pub async fn revoke_window(&self, dev: DeviceHandle) -> Result<(), Error> {
        crate::window::revoke(self.matter, self.crypto, dev.fabric_index, dev.node_id).await
    }

    /// Read the device's commissioning window and fabrics.
    pub async fn read_window(
        &self,
        dev: DeviceHandle,
    ) -> Result<crate::window::WindowState, Error> {
        crate::window::read(self.matter, self.crypto, dev.fabric_index, dev.node_id).await
    }

    /// Read the device's clock and time setup; `our_node_id` is ours on its
    /// fabric.
    pub async fn read_time(
        &self,
        dev: DeviceHandle,
        our_node_id: u64,
    ) -> Result<crate::api::DeviceTime, Error> {
        crate::time::read(
            self.matter,
            self.crypto,
            dev.fabric_index,
            dev.node_id,
            our_node_id,
        )
        .await
    }

    /// Set the device's UTC time to `now`.
    pub async fn set_utc_time(
        &self,
        dev: DeviceHandle,
        now: &crate::time::HostTime,
    ) -> Result<(), Error> {
        crate::time::set_utc(self.matter, self.crypto, dev.fabric_index, dev.node_id, now).await
    }

    /// Set the device's time zone; answers whether it needs its DST offsets set.
    pub async fn set_time_zone(
        &self,
        dev: DeviceHandle,
        zone: &crate::time::HostZone,
    ) -> Result<bool, Error> {
        crate::time::set_zone(
            self.matter,
            self.crypto,
            dev.fabric_index,
            dev.node_id,
            zone,
        )
        .await
    }

    /// Set the device's daylight saving times: the first `max` of `dst`.
    pub async fn set_dst_offsets(
        &self,
        dev: DeviceHandle,
        dst: &[crate::time::DstPeriod],
        max: usize,
    ) -> Result<(), Error> {
        crate::time::set_dst(
            self.matter,
            self.crypto,
            dev.fabric_index,
            dev.node_id,
            dst,
            max,
        )
        .await
    }

    /// Make node `source`, on the device's fabric, its trusted time source.
    pub async fn set_trusted_time_source(
        &self,
        dev: DeviceHandle,
        source: u64,
    ) -> Result<(), Error> {
        crate::time::set_trusted_source(
            self.matter,
            self.crypto,
            dev.fabric_index,
            dev.node_id,
            source,
        )
        .await
    }

    /// Read a device's stable identity (`UniqueID` / `SerialNumber` /
    /// `NodeLabel`) from BasicInformation over a fresh CASE session. Used to list
    /// a device once commissioned or found on our fabric.
    pub async fn read_basic_info(&self, dev: DeviceHandle) -> crate::model::DeviceIdentity {
        crate::basic_info::read_basic_info(self.matter, self.crypto, dev.fabric_index, dev.node_id)
            .await
    }

    /// Retrieve a diagnostic log (`intent`) from a commissioned device, returning
    /// the raw bytes. Handles inline (small) and BDX-pushed (large) delivery; the
    /// transport pump and [`Self::run_node`], with the same `uploads`, must be
    /// running in sibling tasks.
    pub async fn retrieve_logs(
        &self,
        dev: DeviceHandle,
        intent: LogIntent,
        uploads: &crate::logs::LogUploads,
    ) -> Result<Vec<u8>, Error> {
        crate::logs::retrieve_logs(
            self.matter,
            self.crypto,
            dev.fabric_index,
            dev.node_id,
            intent,
            uploads,
        )
        .await
    }

    /// Remove our fabric from the device (`RemoveFabric`), self-destructing the
    /// controller's NOC. Decommissioning, and also the orphaned-fabric cleanup
    /// primitive.
    ///
    /// `RemoveFabric` takes the device's own index of our fabric, which is
    /// unrelated to ours, so it is read first (`CurrentFabricIndex`).
    pub async fn decommission(&self, dev: DeviceHandle) -> Result<(), Error> {
        let device_fab_idx = self.device_fabric_index(dev).await?;

        let exchange =
            Exchange::initiate(self.matter, self.crypto, dev.fabric_index, dev.node_id).await?;

        exchange
            .operational_credentials()
            .remove_fabric(0, |req| req.fabric_index(device_fab_idx)?.end())
            .await?
            .complete()
            .await?;

        info!("decommissioned: removed device fabric index {device_fab_idx}");

        // NOTE: the stale session is dropped by the *caller*, not here. This
        // exchange queues a trailing close on that session for the transport
        // pump to send; removing the session first makes the pump log a TX
        // failure for it. See `forget_sessions`.

        Ok(())
    }

    /// Remove another controller's fabric from the device, by the device's
    /// index of it.
    pub async fn remove_device_fabric(
        &self,
        dev: DeviceHandle,
        device_fab_idx: u8,
    ) -> Result<(), Error> {
        let exchange =
            Exchange::initiate(self.matter, self.crypto, dev.fabric_index, dev.node_id).await?;

        exchange
            .operational_credentials()
            .remove_fabric(0, |req| req.fabric_index(device_fab_idx)?.end())
            .await?
            .complete()
            .await?;

        info!(
            "removed fabric index {device_fab_idx} from device 0x{:016X}",
            dev.node_id
        );

        Ok(())
    }

    /// The fabrics the device is on, every one.
    pub async fn read_fabrics(&self, dev: DeviceHandle) -> Result<DeviceHealth, Error> {
        crate::diagnostics::read_fabrics(self.matter, self.crypto, dev.fabric_index, dev.node_id)
            .await
    }

    /// The device's index of our fabric.
    async fn device_fabric_index(&self, dev: DeviceHandle) -> Result<u8, Error> {
        let exchange =
            Exchange::initiate(self.matter, self.crypto, dev.fabric_index, dev.node_id).await?;

        let mut chunk = exchange
            .read_with(|msg| {
                Ok(msg
                    .attr_requests()?
                    .operational_credentials_read()
                    .current_fabric_index(0)?
                    .end()?
                    .fabric_filtered(true)?
                    .end()?)
            })
            .await?;

        let mut fab_idx = None;
        for (_endpoint, result) in chunk
            .response()?
            .operational_credentials_read_resp()
            .current_fabric_index()
        {
            fab_idx = Some(result?);
        }
        while let Some(next) = chunk.complete().await? {
            chunk = next;
        }

        fab_idx.ok_or_else(|| ErrorCode::NotFound.into())
    }

    /// Drop any secure session we still hold with `dev`, returning how many were
    /// removed.
    ///
    /// Call this whenever we stop considering `dev` ours - after `RemoveFabric`,
    /// and also when we give up on an unreachable device and drop it locally.
    /// A session the peer no longer honours is not inert: the next thing that
    /// addresses that node resumes it, the device answers with an unsecured
    /// `SessionNotFound`, and the two nodes can end up trading Status Reports.
    /// Dropping it forces a clean CASE handshake if the device ever returns.
    pub fn forget_sessions(&self, dev: DeviceHandle) -> usize {
        let dropped = remove_sessions(self.matter, |sess| {
            sess.is_encrypted()
                && sess.get_local_fabric_idx() == dev.fabric_index.get()
                && sess.get_peer_node_id() == Some(dev.node_id)
        });

        if dropped > 0 {
            info!(
                "dropped {dropped} stale session(s) for node 0x{:016X}",
                dev.node_id
            );
        }

        dropped
    }

    /// Ask the device to physically identify itself (blink LED / beep) for
    /// `secs` seconds, via the Identify cluster (`0x0003`) on `endpoint`.
    ///
    /// Lets a technician locate which physical unit a UI entry corresponds to —
    /// the standard Matter "which one is this?" affordance. `endpoint` is the
    /// application endpoint hosting Identify (commonly `1`); pass `0` to target
    /// the root node if the device puts Identify there.
    pub async fn identify(&self, dev: DeviceHandle, endpoint: u16, secs: u16) -> Result<(), Error> {
        let exchange =
            Exchange::initiate(self.matter, self.crypto, dev.fabric_index, dev.node_id).await?;

        // `identify` is a DefaultSuccess command — it returns `()` and drains the
        // response internally (no handle to `.complete()`).
        exchange
            .identify()
            .identify(endpoint, |req| req.identify_time(secs)?.end())
            .await?;

        info!(
            "identify: device 0x{:016X} ep{endpoint} for {secs}s",
            dev.node_id
        );
        Ok(())
    }

    /// Register `our_node_id` for the Check-Ins of the device, with a fresh
    /// key; returns the key and the device's Check-In counter.
    pub async fn register_check_ins(
        &self,
        dev: DeviceHandle,
        our_node_id: u64,
    ) -> Result<([u8; crate::icd::KEY_LEN], u32), Error> {
        let mut key = [0; crate::icd::KEY_LEN];
        self.crypto.rand()?.fill_bytes(&mut key);

        let counter = crate::icd::register(
            self.matter,
            self.crypto,
            dev.fabric_index,
            dev.node_id,
            our_node_id,
            &key,
        )
        .await?;

        info!(
            "icd: registered for the Check-Ins of device 0x{:016X}, its counter at {counter}",
            dev.node_id
        );
        Ok((key, counter))
    }

    /// Ask the device to stay active for `duration_ms` more; returns how long
    /// it promises to.
    pub async fn stay_active(&self, dev: DeviceHandle, duration_ms: u32) -> Result<u32, Error> {
        crate::icd::stay_active(
            self.matter,
            self.crypto,
            dev.fabric_index,
            dev.node_id,
            duration_ms,
        )
        .await
    }

    /// Drop our registration for the Check-Ins of the device.
    pub async fn unregister_check_ins(
        &self,
        dev: DeviceHandle,
        our_node_id: u64,
    ) -> Result<(), Error> {
        crate::icd::unregister(
            self.matter,
            self.crypto,
            dev.fabric_index,
            dev.node_id,
            our_node_id,
        )
        .await?;

        info!(
            "icd: unregistered from the Check-Ins of device 0x{:016X}",
            dev.node_id
        );
        Ok(())
    }
}

/// Drive `fut` with the standard commissioning timeout, logging on expiry.
async fn with_timeout<F, T>(fut: F, what: &str) -> Result<T, Error>
where
    F: core::future::Future<Output = Result<T, Error>>,
{
    let mut fut = pin!(fut);
    let mut timeout = pin!(Timer::after(Duration::from_secs(COMMISSION_TIMEOUT_SECS)));
    match select(&mut fut, &mut timeout).await {
        Either::First(r) => r,
        Either::Second(_) => {
            error!("{what} timed out after {COMMISSION_TIMEOUT_SECS}s");
            Err(ErrorCode::RxTimeout.into())
        }
    }
}

/// Outcome of [`Controller::commission`].
#[derive(Debug)]
pub enum CommissionFlow {
    /// Commissioning completed.
    Done(CommissionOutcome),
    /// Cancelled before the device completed commissioning: the device was
    /// rolled back (best-effort), so there is nothing to clean up.
    Cancelled,
    /// The device commissioned over Bluetooth LE joins a network of this kind,
    /// and none was given or saved. It was left as it was.
    NoNetwork(crate::api::NetworkKind),
}

/// Follows a commission for its caller, and cancels it at the caller's word:
/// matter-peek's side of rs-matter's [`CommissionHooks`].
pub struct Progress<'a> {
    listener: Option<&'a dyn CommissionListener>,
    /// Waited on only by the running commission, which is one task.
    cancel: &'a CancelSignal,
}

impl<'a> Progress<'a> {
    pub fn new(listener: Option<&'a dyn CommissionListener>, cancel: &'a CancelSignal) -> Self {
        Self { listener, cancel }
    }

    /// Report that the commission starts `step`.
    pub fn report(&self, step: CommissionStep) {
        if let Some(listener) = self.listener {
            listener.on_step(step, StepStatus::Started);
        }
    }

    /// Whether the caller cancelled the commission.
    pub fn is_cancelled(&self) -> bool {
        self.cancel.access(|cancel| *cancel)
    }

    /// `fut`, unless the caller cancels the commission first: then
    /// [`ErrorCode::Cancelled`].
    pub async fn cancellable<T, F>(&self, fut: F) -> Result<T, Error>
    where
        F: Future<Output = Result<T, Error>>,
    {
        match select(fut, self.wait_cancelled()).await {
            Either::First(result) => result,
            Either::Second(()) => Err(ErrorCode::Cancelled.into()),
        }
    }

    /// Wait for `duration`, unless the caller cancels the commission first: then
    /// [`ErrorCode::Cancelled`].
    #[cfg(feature = "ble")]
    pub async fn sleep(&self, duration: Duration) -> Result<(), Error> {
        match select(Timer::after(duration), self.wait_cancelled()).await {
            Either::First(_) => Ok(()),
            Either::Second(()) => Err(ErrorCode::Cancelled.into()),
        }
    }

    async fn wait_cancelled(&self) {
        self.cancel.wait(|cancel| cancel.then_some(())).await
    }
}

impl CommissionHooks for Progress<'_> {
    fn step(&self, step: onboard::CommissionStep) {
        self.report(match step {
            onboard::CommissionStep::Pase => CommissionStep::Pase,
            onboard::CommissionStep::ArmFailSafe => CommissionStep::ArmFailSafe,
            onboard::CommissionStep::DeviceAttestation => CommissionStep::DeviceAttestation,
            onboard::CommissionStep::CsrRequest => CommissionStep::CsrRequest,
            onboard::CommissionStep::AddTrustedRootCertificate => {
                CommissionStep::AddTrustedRootCertificate
            }
            onboard::CommissionStep::AddNoc => CommissionStep::AddNoc,
            onboard::CommissionStep::FindOperational => CommissionStep::FindOperational,
            onboard::CommissionStep::CommissioningComplete => CommissionStep::CommissioningComplete,
            onboard::CommissionStep::Cleanup => CommissionStep::Cleanup,
        });
    }

    fn cancelled(&self) -> impl Future<Output = ()> + MaybeSend {
        self.wait_cancelled()
    }
}

/// Remove every (non-reserved) session matching `predicate`, returning how many
/// were dropped.
///
/// Wakes the transport's session-removed waiters when anything was dropped, as
/// rs-matter does itself when it removes sessions.
pub(crate) fn remove_sessions<F>(matter: &Matter<'_>, predicate: F) -> usize
where
    F: FnMut(&Session) -> bool,
{
    let removed = matter.with_state(|state| state.sessions.remove_where(predicate));

    if removed > 0 {
        matter.transport().notify_session_removed();
    }

    removed
}

/// What a fabric found on a device means to the orphaned-fabric sweep.
///
/// See [`classify_fabric`]. The distinction that matters is `Live` vs `Orphan`:
/// both are *our* fabrics, but only one of them is safe to reclaim.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FabricVerdict {
    /// Belongs to another administrator — never touch it.
    NotOurs,
    /// Ours, and a store record still points at it: this device's *current*
    /// commissioning. Removing it would decommission the device.
    Live,
    /// Ours, with no record pointing at it: a slot we leaked on a previous run.
    Orphan,
}

/// Classify one `FabricDescriptor` read off a device during the sweep.
///
/// "Ours" is `root_public_key` == our RCAC public key **and** `fabric_id` ==
/// ours (belt-and-suspenders). Among ours, a `device_node_id` that appears in
/// `live_node_ids` is the device's live commissioning, not a leak.
///
/// Pure (no I/O) so it is unit-testable in isolation.
pub fn classify_fabric(
    root_public_key: &[u8],
    fabric_id: u64,
    device_node_id: u64,
    our_rcac_pubkey: &[u8],
    our_fabric_id: u64,
    live_node_ids: &[u64],
) -> FabricVerdict {
    if root_public_key != our_rcac_pubkey || fabric_id != our_fabric_id {
        return FabricVerdict::NotOurs;
    }
    if live_node_ids.contains(&device_node_id) {
        return FabricVerdict::Live;
    }
    FabricVerdict::Orphan
}

#[cfg(test)]
mod tests {
    use super::{classify_fabric, FabricVerdict};

    const OURS: &[u8] = b"our-rcac-public-key";
    const THEIRS: &[u8] = b"someone-elses-rcac-key";
    const FABRIC: u64 = 1;
    const NODE: u64 = 0x1122_3344_5566_7788;

    #[test]
    fn another_admins_fabric_is_never_touched() {
        assert_eq!(
            classify_fabric(THEIRS, FABRIC, NODE, OURS, FABRIC, &[]),
            FabricVerdict::NotOurs
        );
    }

    #[test]
    fn our_key_on_a_different_fabric_id_is_not_ours() {
        assert_eq!(
            classify_fabric(OURS, FABRIC + 1, NODE, OURS, FABRIC, &[]),
            FabricVerdict::NotOurs
        );
    }

    #[test]
    fn our_fabric_with_no_record_is_an_orphan() {
        assert_eq!(
            classify_fabric(OURS, FABRIC, NODE, OURS, FABRIC, &[]),
            FabricVerdict::Orphan
        );
        // A record for a *different* device does not protect this one.
        assert_eq!(
            classify_fabric(OURS, FABRIC, NODE, OURS, FABRIC, &[NODE + 1]),
            FabricVerdict::Orphan
        );
    }

    /// The regression test: re-commissioning a device we already hold must not
    /// sweep away the fabric it is currently commissioned into. Doing so
    /// decommissioned the device instead of re-commissioning it.
    #[test]
    fn our_fabric_with_a_live_record_is_kept() {
        assert_eq!(
            classify_fabric(OURS, FABRIC, NODE, OURS, FABRIC, &[NODE]),
            FabricVerdict::Live
        );
        assert_eq!(
            classify_fabric(OURS, FABRIC, NODE, OURS, FABRIC, &[7, NODE, 9]),
            FabricVerdict::Live
        );
    }
}
