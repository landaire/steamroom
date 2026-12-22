//! Which message answers which call.

use super::IncomingMsg;
use crate::depot::AppId;
use crate::depot::DepotId;
use crate::depot::PackageId;
use crate::generated;
use crate::messages::EMsg;
use prost::Message;
use std::time::Duration;

/// How long a call waits for Steam. SteamKit gives its jobs the same time,
/// and adds it again whenever Steam says it is still working on one
/// (`AsyncJob.Timeout`, `AsyncJob.Heartbeat`).
pub(crate) const CALL_TIMEOUT: Duration = Duration::from_secs(10);

/// The value of a job id field that names no job.
const NO_JOB: u64 = u64::MAX;

/// What the body of an answer says about its call, for an answer that names
/// no job.
#[derive(Clone, Debug)]
pub(super) enum Echo {
    /// Nothing: any message of the right kind is taken.
    Nothing,
    /// The answer always names its job.
    AlwaysNamesJob,
    Depot(DepotId),
    Apps(Vec<AppId>),
    Packages(Vec<PackageId>),
}

/// Recognizes the answer to a call.
#[derive(Clone, Debug)]
pub(super) struct Expected {
    pub(super) emsg: EMsg,
    /// The job id the call was sent with. A logon has none.
    pub(super) job_id: Option<u64>,
    pub(super) echo: Echo,
}

impl Expected {
    /// `live` is false on a replayed connection. Its answers name the jobs of
    /// the recorded client, so there the order of the recording decides.
    pub(super) fn matches(&self, msg: &IncomingMsg, live: bool) -> bool {
        if !live {
            return msg.emsg == self.emsg;
        }
        if let (Some(target), Some(job_id)) = (target_job(msg), self.job_id) {
            return target == job_id
                && (msg.emsg == self.emsg || msg.emsg == EMsg::DEST_JOB_FAILED);
        }
        msg.emsg == self.emsg && self.echo.allows(msg)
    }

    /// Steam is still working on the call.
    pub(super) fn is_progress(&self, msg: &IncomingMsg) -> bool {
        msg.emsg == EMsg::JOB_HEARTBEAT && self.job_id.is_some() && target_job(msg) == self.job_id
    }
}

fn target_job(msg: &IncomingMsg) -> Option<u64> {
    msg.header.jobid_target.filter(|id| *id != NO_JOB)
}

impl Echo {
    /// Whether the message names nothing the call did not ask for. An
    /// unreadable body is allowed: the call then reports it.
    fn allows(&self, msg: &IncomingMsg) -> bool {
        match self {
            Self::Nothing => return true,
            Self::AlwaysNamesJob => return false,
            _ => {}
        }
        match msg.emsg {
            EMsg::CLIENT_GET_DEPOT_DECRYPTION_KEY_RESPONSE => {
                generated::CMsgClientGetDepotDecryptionKeyResponse::decode(&*msg.body).map_or(
                    true,
                    |r| {
                        r.depot_id
                            .is_none_or(|id| matches!(self, Self::Depot(asked) if asked.0 == id))
                    },
                )
            }
            EMsg::CLIENT_PICS_ACCESS_TOKEN_RESPONSE => {
                generated::CMsgClientPicsAccessTokenResponse::decode(&*msg.body).map_or(true, |r| {
                    let apps = r.app_access_tokens.iter().filter_map(|t| t.appid);
                    let packages = r.package_access_tokens.iter().filter_map(|t| t.packageid);
                    self.asked_for_all(
                        apps.chain(r.app_denied_tokens.iter().copied()),
                        packages.chain(r.package_denied_tokens.iter().copied()),
                    )
                })
            }
            EMsg::CLIENT_PICS_PRODUCT_INFO_RESPONSE => {
                generated::CMsgClientPicsProductInfoResponse::decode(&*msg.body).map_or(true, |r| {
                    let apps = r.apps.iter().filter_map(|a| a.appid);
                    let packages = r.packages.iter().filter_map(|p| p.packageid);
                    self.asked_for_all(
                        apps.chain(r.unknown_appids.iter().copied()),
                        packages.chain(r.unknown_packageids.iter().copied()),
                    )
                })
            }
            _ => true,
        }
    }

    fn asked_for_all(
        &self,
        mut apps: impl Iterator<Item = u32>,
        mut packages: impl Iterator<Item = u32>,
    ) -> bool {
        apps.all(|id| matches!(self, Self::Apps(asked) if asked.contains(&AppId(id))))
            && packages
                .all(|id| matches!(self, Self::Packages(asked) if asked.contains(&PackageId(id))))
    }
}
