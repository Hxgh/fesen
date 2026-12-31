use super::{
    Core, State,
    types::{HostUpdate, Sharing},
};
use crate::{control::Link, local::Local, platform::Network, probe};
use fesen_acl::Rules;
use fesen_proto::{
    Call, Code, DeviceProfile, HostOs, MemberPref, Publication, ServiceKind, ShareScope, View,
    valid_id, valid_label,
};
use std::{collections::HashSet, net::Ipv4Addr, sync::Arc};

fn publication_for_network(saved: &Publication, network: &Network) -> Result<Publication, Code> {
    let mut service = saved.clone();
    if service.follow_local {
        let (old, port) = saved.single_target().ok_or(Code::Invalid)?;
        let current = network.unique_local_ipv4().ok_or(Code::NetworkChanged)?;
        if old != current {
            if service.name == old.to_string() {
                service.name = current.to_string();
            }
            service.rules = Rules::parse(&current.to_string(), &port.to_string())
                .map_err(|_| Code::Invalid)?;
        }
    }
    Ok(service)
}

impl Core {
    pub(super) async fn share(&self, id: String, enabled: bool) -> Result<(), Code> {
        self.share_many(vec![id], enabled).await
    }

    pub(super) async fn share_many(&self, ids: Vec<String>, enabled: bool) -> Result<(), Code> {
        let mut unique = Vec::new();
        let mut seen = HashSet::new();
        for id in ids {
            if !valid_id(&id) {
                return Err(Code::Invalid);
            }
            if seen.insert(id.clone()) {
                unique.push(id);
            }
        }
        if unique.is_empty() || unique.len() > 32 {
            return Err(Code::Invalid);
        }
        if !enabled {
            {
                let state = self.state.lock().unwrap();
                if unique
                    .iter()
                    .any(|id| !state.local.shares().iter().any(|s| &s.id == id))
                {
                    return Err(Code::Invalid);
                }
            }
            return self.unpublish_many(&unique).await;
        }
        self.publish_shares(unique, None).await
    }

    async fn publish_shares(&self, mut unique: Vec<String>, restore: Option<&Arc<Link>>) -> Result<(), Code> {
        if self.refresh_network().await {
            return Err(Code::NetworkChanged);
        }
        let (link, net, to_publish) = {
            let state = self.state.lock().unwrap();
            if let Some(link) = restore {
                if !Self::is_link(&state, link) || !state.local.auto_share {
                    return Ok(());
                }
                let allowed = state.local.restorable_share_ids(&state.network);
                unique.retain(|id| allowed.contains(id));
            }
            let shares = state.local.shares();
            if unique.iter().any(|id| !shares.iter().any(|s| &s.id == id)) {
                return Err(Code::Invalid);
            }
            let pending: Vec<Publication> = unique
                .iter()
                .filter(|id| !state.sharing.contains_key(*id))
                .filter_map(|id| shares.iter().find(|s| &s.id == id))
                .map(|s| publication_for_network(s, &state.network))
                .collect::<Result<_, _>>()?;
            if pending.is_empty() {
                return Ok(());
            }
            if !state.network.known() {
                return Err(Code::NetworkChanged);
            }
            let link = state.link.clone().ok_or(Code::NotConnected)?;
            if !link.direct.membership.is_fresh() {
                return Err(Code::NotConnected);
            }
            (link, state.network.clone(), pending)
        };
        let results = futures_util::future::join_all(to_publish.into_iter().map(|service| {
            let link = link.clone();
            async move {
                let res = link
                    .call(Call::Publish {
                        service: service.clone(),
                    })
                    .await;
                (service, res)
            }
        }))
        .await;
        let mut first_error = None;
        let mut disconnected = false;
        let mut published = Vec::new();
        for (service, res) in results {
            match res {
                Ok(()) => published.push(service),
                Err(e) => {
                    if e == Code::NotConnected {
                        disconnected = true;
                    }
                    if first_error.is_none() {
                        first_error = Some(e);
                    }
                }
            }
        }
        if disconnected {
            self.disconnect(true);
            return Err(first_error.unwrap_or(Code::NotConnected));
        }
        if !published.is_empty() {
            let mut state = self.state.lock().unwrap();
            let permitted = restore.is_none() || (state.local.auto_share && {
                let allowed = state.local.restorable_share_ids(&state.network);
                published.iter().all(|s| allowed.contains(&s.id))
            });
            if !permitted || !state.network.same_physical_underlay(&net)
                || (state.network != net && published.iter().any(|s| {
                    net.share_lan(&s.rules.ips) != state.network.share_lan(&s.rules.ips)
                }))
                || !Self::is_link(&state, &link)
                || link.direct.cancel.is_cancelled()
            {
                drop(state);
                link.direct.close();
                return Err(Code::NetworkChanged);
            }
            let mut next = state.local.clone();
            for service in published {
                if let Some(saved) = next.shares_mut()?.iter_mut().find(|s| s.id == service.id) {
                    saved.clone_from(&service);
                }
                next.record_share_active(&service.id, Some(&net));
                state.sharing.insert(
                    service.id.clone(),
                    Sharing {
                        publication: service,
                        cancel: link.direct.cancel.child_token(),
                    },
                );
            }
            let saved = next.save(&self.dir);
            state.local = next;
            state.auto_share_blocked &= state.sharing.len() < state.local.active_share_count();
            if first_error.is_none() {
                state.error = None;
            }
            drop(state);
            self.changed();
            saved?;
        }
        first_error.map_or(Ok(()), Err)
    }

    pub(super) async fn unpublish_many(&self, ids: &[String]) -> Result<(), Code> {
        if ids.is_empty() {
            return Ok(());
        }
        let (link, active_ids, saved) = {
            let mut state = self.state.lock().unwrap();
            let mut removed = Vec::new();
            for id in ids {
                state.local.record_share_active(id, None);
                if let Some(share) = state.sharing.remove(id) {
                    share.cancel.cancel();
                    removed.push(id.clone());
                }
            }
            state.auto_share_blocked &= state.sharing.len() < state.local.active_share_count();
            (state.link.clone(), removed, state.local.save(&self.dir))
        };
        if active_ids.is_empty() {
            self.bump_status();
            return saved;
        }
        self.changed();
        if let Some(link) = link {
            let results = futures_util::future::join_all(active_ids.iter().map(|id| {
                let link = link.clone();
                let id = id.clone();
                async move { link.call(Call::Unpublish { id }).await }
            }))
            .await;
            if results.into_iter().any(|r| r.is_err()) {
                self.disconnect(true);
                return Err(Code::NotConnected);
            }
        }
        saved
    }

    pub(super) async fn remove_shares(self: &Arc<Self>, ids: Vec<String>) -> Result<(), Code> {
        let mut unique = Vec::new();
        let mut seen = HashSet::new();
        for id in ids {
            if !valid_id(&id) {
                return Err(Code::Invalid);
            }
            if seen.insert(id.clone()) {
                unique.push(id);
            }
        }
        if unique.is_empty() || unique.len() > 32 {
            return Err(Code::Invalid);
        }
        self.unpublish_many(&unique).await?;
        let id_set: HashSet<&str> = unique.iter().map(String::as_str).collect();
        self.edit(|l| {
            for id in &unique {
                l.record_share_active(id, None);
            }
            let shares = l.shares_mut()?;
            let mut touched_ips = HashSet::new();
            for s in shares.iter() {
                if id_set.contains(s.id.as_str())
                    && let Some(ip) = s.single_ip()
                {
                    touched_ips.insert(ip);
                }
            }
            shares.retain(|s| !id_set.contains(s.id.as_str()));
            for ip in touched_ips {
                normalize_ip_host_os(shares, ip);
            }
            Ok(())
        })?;
        self.push_profile_bg();
        Ok(())
    }

    pub(super) async fn set_scope(
        self: &Arc<Self>,
        ids: Vec<String>,
        scope: ShareScope,
    ) -> Result<(), Code> {
        let mut unique = Vec::new();
        let mut seen = HashSet::new();
        for id in ids {
            if !valid_id(&id) {
                return Err(Code::Invalid);
            }
            if seen.insert(id.clone()) {
                unique.push(id);
            }
        }
        if unique.is_empty() || unique.len() > 32 {
            return Err(Code::Invalid);
        }
        let (link, updates) = {
            let mut state = self.state.lock().unwrap();
            let member = state.local.active_member().ok_or(Code::Unauthorized)?;
            let scope = scope.checked_for_owner(member)?;
            let mut next = state.local.clone();
            let shares = next.shares_mut()?;
            if unique.iter().any(|id| !shares.iter().any(|s| &s.id == id)) {
                return Err(Code::Invalid);
            }
            for share in shares.iter_mut() {
                if seen.contains(&share.id) {
                    share.scope = scope.clone();
                }
            }
            (state.link.clone(), self.save_share_changes(&mut state, next)?)
        };
        let result = self.republish_scopes(link, updates).await;
        self.push_profile_bg();
        self.changed();
        result
    }

    // Target changes have already been unpublished. For scope-only edits,
    // keep the share token and revoke only flows that lost access.
    fn save_share_changes(&self, state: &mut State, next: Local) -> Result<Vec<Publication>, Code> {
        let member = next.active_member().ok_or(Code::Unauthorized)?;
        next.save(&self.dir)?;
        let mut updates = Vec::new();
        for saved in next.shares() {
            if let Some(active) = state.sharing.get_mut(&saved.id)
                && active.publication.scope != saved.scope
            {
                active.publication.scope.clone_from(&saved.scope);
                self.traffic
                    .drop_unauthorized_flows(&saved.id, member, &saved.scope);
                updates.push(active.publication.clone());
            }
        }
        state.local = next;
        Ok(updates)
    }

    async fn republish_scopes(
        &self,
        link: Option<Arc<Link>>,
        to_publish: Vec<Publication>,
    ) -> Result<(), Code> {
        let mut first_error = None;
        if let Some(link) = link
            && !to_publish.is_empty()
        {
            let results = futures_util::future::join_all(to_publish.into_iter().map(
                |service| {
                    let link = link.clone();
                    async move {
                        let id = service.id.clone();
                        let res = link.call(Call::Publish { service }).await;
                        (id, res)
                    }
                },
            ))
            .await;
            let mut failed_ids = Vec::new();
            for (id, res) in results {
                if let Err(err) = res {
                    failed_ids.push(id);
                    if first_error.is_none() {
                        first_error = Some(err);
                    }
                }
            }
            if !failed_ids.is_empty() {
                {
                    let mut state = self.state.lock().unwrap();
                    let mut next = state.local.clone();
                    for id in &failed_ids {
                        next.record_share_active(id, None);
                        if Self::is_link(&state, &link)
                            && let Some(share) = state.sharing.remove(id)
                        {
                            share.cancel.cancel();
                        }
                    }
                    let _ = next.save(&self.dir);
                    state.local = next;
                    state.auto_share_blocked &=
                        state.sharing.len() < state.local.active_share_count();
                }
                let _ = futures_util::future::join_all(failed_ids.into_iter().map(|id| {
                    let link = link.clone();
                    async move { link.call(Call::Unpublish { id }).await }
                }))
                .await;
            }
        }
        first_error.map_or(Ok(()), Err)
    }

    pub(super) async fn save_host(&self, update: HostUpdate) -> Result<(), Code> {
        let HostUpdate {
            ip,
            follow_local,
            old_ip,
            name,
            host_os,
            mut services,
            publish,
            replace,
            old_host_name,
        } = update;
        if services.is_empty() || services.len() > probe::MAX_HOST_PROBE_PORTS {
            return Err(Code::Invalid);
        }
        let ip_text = ip.to_string();
        Rules::parse(&ip_text, "80").map_err(|_| Code::Invalid)?;
        if follow_local && self.network().unique_local_ipv4() != Some(ip) {
            return Err(Code::NetworkChanged);
        }
        let source_ip = old_ip.unwrap_or(ip);
        let migrating_ip = source_ip != ip;
        let source_ip_text = source_ip.to_string();
        let label = {
            let trimmed = name.trim();
            if trimmed.is_empty() {
                ip_text.clone()
            } else {
                trimmed.to_owned()
            }
        };
        if !valid_label(&label) {
            return Err(Code::Invalid);
        }
        let mut seen_ports = HashSet::new();
        for svc in &services {
            if svc.port == 0 || !seen_ports.insert(svc.port) {
                return Err(Code::Invalid);
            }
        }

        let has_os_port = services
            .iter()
            .any(|s| matches!(s.kind, ServiceKind::Ssh | ServiceKind::Rdp));
        let host_os = if has_os_port { host_os } else { None };
        let old_name_cmp = old_host_name
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned);

        let (remove_ids, stop_before_update_ids) = {
            let state = self.state.lock().unwrap();
            let owner = state.local.active_member().ok_or(Code::Unauthorized)?;
            for svc in &mut services {
                svc.scope = std::mem::take(&mut svc.scope).checked_for_owner(owner)?;
            }
            if migrating_ip
                && state
                    .local
                    .shares()
                    .iter()
                    .any(|s| s.single_ip() == Some(ip))
            {
                return Err(Code::Conflict);
            }
            let mut remove_ids = Vec::new();
            let mut stop_ids = Vec::new();
            for share in state.local.shares() {
                if share.single_ip() != Some(source_ip) {
                    continue;
                }
                let [port] = share.rules.ports.as_slice() else {
                    continue;
                };
                if port.start != port.end {
                    continue;
                }
                let found = services.iter().find(|s| s.port == port.start);
                match found {
                    None if replace => remove_ids.push(share.id.clone()),
                    Some(svc) if state.sharing.contains_key(&share.id) => {
                        let rename = !replace
                            || share.name == source_ip_text
                            || share.name == ip_text
                            || old_name_cmp.as_ref().is_some_and(|old| &share.name == old);
                        let next_name = if rename { &label } else { &share.name };
                        // Saving a complete host propagates its OS to every port,
                        // including HTTP/TCP siblings of the SSH or RDP service.
                        let next_os = if replace
                            || matches!(svc.kind, ServiceKind::Ssh | ServiceKind::Rdp)
                        {
                            host_os
                        } else {
                            None
                        };
                        if migrating_ip
                            || follow_local != share.follow_local
                            || next_name != &share.name
                            || share.effective_kind() != svc.kind
                            || share.host_os != next_os
                        {
                            stop_ids.push(share.id.clone());
                        }
                    }
                    _ => {}
                }
            }
            (remove_ids, stop_ids)
        };

        let mut stop_all = Vec::with_capacity(remove_ids.len() + stop_before_update_ids.len());
        stop_all.extend(remove_ids.iter().cloned());
        stop_all.extend(stop_before_update_ids.iter().cloned());
        self.unpublish_many(&stop_all).await?;

        let (publish_ids, republish_ids, link, updates) = {
            let mut state = self.state.lock().unwrap();
            if migrating_ip
                && state
                    .local
                    .shares()
                    .iter()
                    .any(|s| s.single_ip() == Some(ip))
            {
                return Err(Code::Conflict);
            }
            let remove_set: HashSet<&str> = remove_ids.iter().map(String::as_str).collect();
            let stop_set: HashSet<&str> =
                stop_before_update_ids.iter().map(String::as_str).collect();
            let mut next = state.local.clone();
            for id in &remove_ids {
                next.record_share_active(id, None);
            }
            let mut publish_ids = Vec::new();
            let mut republish_ids = Vec::new();
            let mut changed_targets = Vec::new();
            let mut new_entries = Vec::new();
            {
                let shares = next.shares_mut()?;
                if !remove_set.is_empty() {
                    shares.retain(|s| !remove_set.contains(s.id.as_str()));
                }
                for svc in &services {
                    let existing = shares.iter_mut().find(|s| {
                        s.single_ip() == Some(source_ip)
                            && matches!(
                                s.rules.ports.as_slice(),
                                [p] if p.start == svc.port && p.end == svc.port
                            )
                    });
                    if let Some(share) = existing {
                        if migrating_ip || share.follow_local != follow_local {
                            changed_targets.push(share.id.clone());
                        }
                        share.follow_local = follow_local;
                        if migrating_ip {
                            share.rules = Rules::parse(&ip_text, &svc.port.to_string())
                                .map_err(|_| Code::Invalid)?;
                        }
                        let rename = !replace
                            || share.name == source_ip_text
                            || share.name == ip_text
                            || old_name_cmp.as_ref().is_some_and(|old| &share.name == old);
                        if rename {
                            share.name = label.clone();
                        }
                        share.kind = Some(svc.kind);
                        share.http = svc.kind == ServiceKind::Http;
                        share.host_os = if matches!(svc.kind, ServiceKind::Ssh | ServiceKind::Rdp) {
                            host_os
                        } else {
                            None
                        };
                        share.scope = svc.scope.clone();
                        if stop_set.contains(share.id.as_str()) {
                            republish_ids.push(share.id.clone());
                        } else if publish {
                            publish_ids.push(share.id.clone());
                        }
                    } else {
                        let id = hex::encode(rand::random::<[u8; 16]>());
                        let rule = Publication {
                            follow_local,
                            id: id.clone(),
                            name: label.clone(),
                            rules: Rules::parse(&ip_text, &svc.port.to_string())
                                .map_err(|_| Code::Invalid)?,
                            http: svc.kind == ServiceKind::Http,
                            kind: Some(svc.kind),
                            host_os: if matches!(svc.kind, ServiceKind::Ssh | ServiceKind::Rdp) {
                                host_os
                            } else {
                                None
                            },
                            scope: svc.scope.clone(),
                        }
                        .checked()?;
                        publish_ids.push(id);
                        new_entries.push(rule);
                    }
                }
                if shares.len() + new_entries.len() > 32 {
                    return Err(Code::Limit);
                }
                shares.extend(new_entries);
                if migrating_ip {
                    normalize_ip_host_os(shares, source_ip);
                }
                normalize_ip_host_os(shares, ip);
            }
            for id in changed_targets {
                next.record_share_active(&id, None);
            }
            let updates = self.save_share_changes(&mut state, next)?;
            (publish_ids, republish_ids, state.link.clone(), updates)
        };
        self.bump_status();
        self.republish_scopes(link, updates).await?;

        let mut to_share = republish_ids;
        if publish {
            for id in publish_ids {
                if !to_share.contains(&id) {
                    to_share.push(id);
                }
            }
        }
        if !to_share.is_empty() {
            self.share_many(to_share, true).await?;
        }
        Ok(())
    }

    pub(super) fn restrict_local(&self) {
        let mut state = self.state.lock().unwrap();
        let had = !state.sharing.is_empty();
        for (_, r) in state.sharing.drain() {
            r.cancel.cancel();
        }
        drop(state);
        if had {
            self.bump_status();
        }
    }

    pub(super) fn push_profile_bg(self: &Arc<Self>) {
        let (link, profile) = {
            let state = self.state.lock().unwrap();
            if !state.local.cloud_backup() {
                return;
            }
            let Some(link) = state.link.clone() else {
                return;
            };
            let profile = DeviceProfile {
                machine_id: self.device_info.machine_id.clone(),
                name: self.device_name(&state.local),
                os: self.device_info.os,
                shares: state.local.shares().to_vec(),
                forwards: state.local.forwards().to_vec(),
                updated_at: 0,
            };
            (link, profile)
        };
        tokio::spawn(async move {
            let _ = link.call(Call::SaveProfile { profile }).await;
        });
    }

    pub(crate) fn update_sync(
        self: &Arc<Self>,
        link: &Arc<Link>,
        prefs: Vec<MemberPref>,
        mut profiles: Vec<DeviceProfile>,
    ) {
        let (labels_changed, to_push) = {
            let mut state = self.state.lock().unwrap();
            if !Self::is_link(&state, link) {
                return;
            }
            for p in &mut profiles {
                if p.machine_id != self.device_info.machine_id {
                    p.forwards.clear();
                }
            }
            state.cloud_profiles = profiles;
            let dirty: HashSet<String> = state.local.dirty_prefs().iter().cloned().collect();
            let before = state.local.labels().to_vec();
            let mut merged: Vec<_> = prefs.into_iter().filter(|p| !dirty.contains(&p.service)).collect();
            // Older servers omit binding. Keep the locally confirmed publisher
            // only for the same alias and target; never infer one for a new rule.
            for pref in &mut merged {
                if pref.binding.is_none() && pref.alias.is_some() && pref.ip.is_some()
                    && let Some(saved) = before.iter().find(|l| {
                        l.service == pref.service && l.alias == pref.alias && l.ip == pref.ip
                    })
                {
                    pref.binding.clone_from(&saved.binding);
                }
            }
            let mut to_push: Vec<MemberPref> = Vec::new();
            for l in &before {
                if dirty.contains(&l.service) {
                    merged.push(l.clone());
                    to_push.push(l.clone());
                }
            }
            for svc in &dirty {
                if !before.iter().any(|l| &l.service == svc) {
                    to_push.push(MemberPref {
                        service: svc.clone(),
                        remark: String::new(),
                        alias: None,
                        ip: None,
                        binding: None,
                    });
                }
            }
            let same = merged == before;
            if !same {
                let mut next = state.local.clone();
                if let Ok(labels) = next.labels_mut() {
                    *labels = merged;
                    if next.save(&self.dir).is_ok() {
                        state.local = next;
                    }
                }
            }
            (!same, to_push)
        };
        if labels_changed {
            self.changed();
        } else {
            self.bump_status();
        }
        if !to_push.is_empty() {
            let core = self.clone();
            let link = link.clone();
            tokio::spawn(async move {
                let mut pushed_all = true;
                for pref in to_push {
                    if link.call(Call::SavePref { pref }).await.is_err() {
                        pushed_all = false;
                    }
                }
                if pushed_all {
                    let _ = core.edit(|local| {
                        local.clear_dirty_prefs();
                        Ok(())
                    });
                }
            });
        }
    }

    pub(crate) fn update_view(self: &Arc<Self>, link: &Arc<Link>, view: View) {
        let (changed, initial_profile) = {
            let mut state = self.state.lock().unwrap();
            if !Self::is_link(&state, link) {
                return;
            }
            let first_view = !link.direct.membership.is_fresh();
            let replaced = link.direct.renew(view.peers);
            // Sync precedes the first View. Wait for the directory before
            // deciding whether the server can preserve restricted scopes.
            let initial_profile = !state.profile_synced
                && (!state.local.shares().is_empty() || !state.local.forwards().is_empty());
            state.profile_synced = true;
            // A peer may replace its socket without ever leaving the service
            // directory. Results from the old session no longer describe it.
            if !replaced.is_empty() && state.view.iter().any(|s| replaced.contains(&s.owner)) {
                state.network_generation += 1;
                self.bump_status();
            }
            let services = view
                .services
                .into_iter()
                .filter(|o| o.owner != link.id)
                .collect::<Vec<_>>();
            for o in &services {
                let label = o
                    .device
                    .as_deref()
                    .filter(|s| !s.trim().is_empty())
                    .unwrap_or(o.member.as_str());
                if !label.is_empty() {
                    if state.peer_names.len() >= 256 && !state.peer_names.contains_key(&o.owner) {
                        state.peer_names.clear();
                    }
                    state.peer_names.insert(o.owner.clone(), label.to_owned());
                }
            }
            state.latest = services.iter().map(|o| o.service.id.clone()).collect();
            let members_changed = view.members != state.members;
            let services_changed = services != state.view;
            let changed = first_view || services_changed || members_changed;
            if services_changed {
                state.view = services;
            }
            if members_changed {
                state.members = view.members;
            }
            (changed, initial_profile)
        };
        if changed {
            self.changed();
        }
        if initial_profile {
            self.push_profile_bg();
        }
        self.restore_shares();
    }

    pub(super) fn restore_shares(self: &Arc<Self>) {
        let (link, ids) = {
            let mut state = self.state.lock().unwrap();
            if !state.restore_pending || !state.local.auto_share {
                return;
            }
            let Some(link) = state.link.clone().filter(|l| l.direct.membership.is_fresh()) else {
                return;
            };
            state.restore_pending = false;
            let mut ids = state.local.restorable_share_ids(&state.network);
            ids.retain(|id| !state.sharing.contains_key(id));
            let blocked = ids.len() + state.sharing.len() < state.local.active_share_count();
            if state.auto_share_blocked != blocked {
                state.auto_share_blocked = blocked;
                self.bump_status();
            }
            (link, ids)
        };
        if !ids.is_empty() {
            let core = self.clone();
            tokio::spawn(async move {
                let _lock = core.operations.lock().await;
                if !core.quit.is_cancelled() {
                    if let Err(Code::ScopeUnsupported) = core.publish_shares(ids, Some(&link)).await {
                        core.report(Code::ScopeUnsupported);
                    }
                    core.changed();
                }
            });
        }
    }
}

pub(super) fn normalize_ip_host_os(shares: &mut [Publication], ip: Ipv4Addr) {
    let resolved = shares
        .iter()
        .filter(|s| s.single_ip() == Some(ip))
        .find_map(|s| match s.effective_kind() {
            ServiceKind::Rdp => Some(HostOs::Windows),
            ServiceKind::Ssh => s.host_os,
            _ => None,
        });
    for s in shares.iter_mut() {
        if s.single_ip() == Some(ip) {
            s.host_os = resolved;
        }
    }
}
