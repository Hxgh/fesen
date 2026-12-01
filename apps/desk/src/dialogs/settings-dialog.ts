import { invoke } from "@tauri-apps/api/core";
import { failure, i18n, t } from "../i18n";
import { osBadge } from "../../../../packages/ui/icons.js";
import { groupByHost, singleIp } from "../../../../packages/ui/host-card.js";
import { closePopoverMenu } from "../../../../packages/ui/popover.js";
import { createGeneralSettingsItems, createSettingsItem, openSettingsModal } from "../../../../packages/ui/settings.js";
import { act, edit, editor, render, request, scale, serverHost, settingsDialog, showDialog, syncBrand, theme } from "../app/runtime";
import { desktop, mac, state } from "../model/state";
import { endpoint } from "../model/net";
import type { DeviceProfile, Share } from "../model/types";
import { button, el, field, notify, str, submit, tool } from "../ui/dom";
import { currentWinSize, getCloseBehavior, isWinSizeDefault, resetDesktopWindowSize, syncCloseBehavior } from "../ui/window";
import { refreshDiagI18n } from "./diag-dialog";
import { refreshSiteDialogI18n } from "./site-dialog";
import { buildSettingsUpdateControl } from "./update-dialog";

let redrawSettingsFooter: (() => void) | null = null;

export function refreshSettingsIfOpen() {
  if (settingsDialog.open) redrawSettingsFooter?.();
}

function openRenameDevice(currentName: string) {
  settingsDialog.close();
  edit(
    t("current_device"),
    submit(t("save")),
    (values) => {
      void act({ op: "rename_device", label: str(values, "label").trim() }, () => editor.close());
    },
    field(t("device"), "label", currentName, { required: true, maxLength: 64 }),
  );
}

function backupRuleChips(p: DeviceProfile, includeShares: boolean): HTMLElement[] {
  const chips: HTMLElement[] = [];
  if (includeShares) {
    const entries = groupByHost(p.shares, (s: Share) => singleIp(s));
    for (const entry of entries) {
      if (entry.grouped && entry.items.length >= 2) {
        chips.push(el("span", "confirm-port", `${entry.ip} (${entry.items.length})`));
      } else {
        const s = (entry.grouped ? entry.items[0] : entry.item) as Share;
        chips.push(el("span", "confirm-port", endpoint(s.rules.ips, s.rules.ports)));
      }
    }
  }
  for (const f of p.forwards) {
    chips.push(el("span", "confirm-port", `127.0.0.1:${f.local_port}`));
  }
  const maxShown = 6;
  if (chips.length > maxShown) {
    const rest = chips.length - maxShown;
    return [...chips.slice(0, maxShown), el("span", "confirm-port muted", `+${rest}`)];
  }
  return chips;
}

function visibleBackupProfiles(): DeviceProfile[] {
  const hasLocalRules = (state.status?.shares.length ?? 0) > 0 || (state.status?.forwards?.length ?? 0) > 0;
  if (hasLocalRules) return [];
  const selfId = state.status?.machine_id;
  if (!selfId) return [];
  return (state.status?.cloud_profiles ?? []).filter(
    (p) => p.machine_id === selfId && (p.shares.length > 0 || p.forwards.length > 0),
  );
}

function openRuleBackupsDialog() {
  settingsDialog.close();
  function draw() {
    const profiles = visibleBackupProfiles();
    if (!profiles.length) {
      editor.close();
      return;
    }
    const cards = profiles.map((p) => {
      const osEl = osBadge(p.os, { fallback: "device", local: true, prefix: t("badge_local") });
      const impBtn = button(t("import_profile"), () => {
        void request({
          op: "import_profile",
          machine_id: p.machine_id,
          import_shares: true,
          import_forwards: true,
        }, false).then((next) => {
          state.status = next;
          editor.close();
          render(true);
          notify(t("profile_imported"));
        }).catch((err) => notify(failure(err), true));
      }, "button");
      const delBtn = tool("close", t("delete_backup"), () => {
        if (!state.status?.online || state.busy) return;
        delBtn.disabled = true;
        void request({ op: "delete_profile", machine_id: p.machine_id }, false)
          .then((next) => {
            state.status = next;
            render(true);
            if (editor.open) draw();
          })
          .catch((err) => {
            delBtn.disabled = !state.status?.online || state.busy;
            notify(failure(err), true);
          });
      });
      if (!state.status?.online) {
        delBtn.disabled = true;
        delBtn.title = `${t("delete_backup")} · ${t("status_disconnected")}`;
      }
      const chips = backupRuleChips(p, true);
      return el(
        "div",
        "confirm-card",
        el(
          "div",
          "confirm-head",
          el(
            "div",
            "backup-card-title",
            ...(osEl ? [osEl] : []),
            el("span", "settings-device-name", p.name),
            el("span", "local-tag", t("badge_local")),
          ),
          el("div", "backup-card-actions", impBtn, delBtn),
        ),
        ...(chips.length ? [el("div", "confirm-ports", ...chips)] : []),
      );
    });
    showDialog(t("rule_backups_title"), cards, [], false);
  }
  draw();
}

export function openSettings() {
  closePopoverMenu();
  let currentBehavior = getCloseBehavior();
  let saveError = false;
  let prefAutoStart: boolean | null = null;
  let autoStartGen = 0;
  let autoStartError = false;
  let pendingAutoConnect: boolean | null = null;
  let pendingAutoShare: boolean | null = null;
  let pendingCloudBackup: boolean | null = null;

  if (desktop) {
    const loadGen = autoStartGen;
    void invoke<boolean>("auto_start_setting", { enabled: null })
      .then((val) => {
        if (loadGen !== autoStartGen) return;
        prefAutoStart = val;
        if (settingsDialog.open) redrawSettingsFooter?.();
      })
      .catch(() => {
        if (loadGen !== autoStartGen) return;
        prefAutoStart = false;
        if (settingsDialog.open) redrawSettingsFooter?.();
      });
  }

  openSettingsModal(settingsDialog, {
    t: (k) => t(k as Parameters<typeof t>[0]),
    theme,
    scale,
    i18n,
    onLocaleChange: () => {
      refreshSiteDialogI18n();
      refreshDiagI18n();
      syncBrand();
      render(true);
    },
    sections(redraw) {
      redrawSettingsFooter = redraw;
      const loggedIn = !!state.status?.member;
      const prefAutoConnect = pendingAutoConnect ?? state.status?.auto_connect ?? true;
      const prefAutoShare = pendingAutoShare ?? state.status?.auto_share ?? true;
      const prefCloudBackup = pendingCloudBackup ?? state.status?.cloud_backup ?? true;
      const generalItems = createGeneralSettingsItems({
        t: (k: string) => t(k as Parameters<typeof t>[0]),
        theme,
        scale,
        i18n,
        onLocaleChange: () => {
          refreshSiteDialogI18n();
          refreshDiagI18n();
          syncBrand();
          render(true);
        },
      }, redraw);

      if (desktop) {
        const autoStartSeg = el("div", "segmented");
        const autoStartReady = prefAutoStart !== null;
        for (const [val, key] of [[true, "backup_on"], [false, "backup_off"]] as const) {
          const active = autoStartReady && val === prefAutoStart;
          const btn = button(t(key), () => {
            if (!autoStartReady || prefAutoStart === val) return;
            const prev = prefAutoStart;
            const gen = ++autoStartGen;
            prefAutoStart = val;
            autoStartError = false;
            redraw();
            void invoke<boolean>("auto_start_setting", { enabled: val })
              .then((saved) => {
                if (gen !== autoStartGen) return;
                prefAutoStart = saved;
                if (settingsDialog.open) redraw();
              })
              .catch(() => {
                if (gen !== autoStartGen) return;
                prefAutoStart = prev;
                autoStartError = true;
                if (settingsDialog.open) redraw();
              });
          }, active ? "active" : "");
          btn.disabled = !autoStartReady;
          btn.setAttribute("aria-pressed", String(active));
          autoStartSeg.append(btn);
        }
        generalItems.push(createSettingsItem({
          title: t("auto_start"),
          sub: autoStartError ? t("auto_start_save_failed") : null,
          badSub: autoStartError,
          control: autoStartSeg,
        }));
      }

      if (mac) {
        const closeSeg = el("div", "segmented");
        for (const [id, key] of [["tray", "close_to_tray"], ["quit", "close_quit"]] as const) {
          const btn = button(t(key), () => {
            if (currentBehavior === id) return;
            currentBehavior = id;
            saveError = false;
            void syncCloseBehavior(id).then((ok) => {
              saveError = !ok;
              if (settingsDialog.open) redraw();
            });
            redraw();
          }, id === currentBehavior ? "active" : "");
          btn.setAttribute("aria-pressed", String(id === currentBehavior));
          closeSeg.append(btn);
        }
        generalItems.push(createSettingsItem({
          title: t("on_window_close"),
          sub: saveError ? t("menu_save_failed") : null,
          badSub: saveError,
          control: closeSeg,
        }));
      }

      if (!desktop) {
        const tileBtn = button(t("quick_tile_add"), () => {
          tileBtn.disabled = true;
          void invoke<string>("add_quick_tile")
            .then((res) => {
              if (res === "added") notify(t("quick_tile_added"));
              else if (res === "already_added") notify(t("quick_tile_already"));
            })
            .catch(() => notify(t("quick_tile_failed"), true))
            .finally(() => { tileBtn.disabled = false; });
        }, "button");
        generalItems.push(createSettingsItem({
          title: t("quick_tile"),
          control: tileBtn,
        }));
      }

      if (desktop) {
        const sz = currentWinSize();
        const resetBtn = button(t("reset_window"), () => void resetDesktopWindowSize(settingsDialog), "button");
        resetBtn.setAttribute("data-win-size-reset", "1");
        resetBtn.disabled = isWinSizeDefault();
        generalItems.push(createSettingsItem({
          title: t("window_size"),
          sub: `${sz.w} × ${sz.h}`,
          monoSub: true,
          subAttrs: { "data-win-size-val": "1" },
          control: resetBtn,
        }));
      }

      const list = [{ id: "general", label: t("settings_tab_general"), items: generalItems }];

      if (loggedIn && state.status) {
        const connItems: HTMLElement[] = [];
        if (state.status.member && state.status.server) {
          const logoutBtn = button(t("logout"), () => {
            settingsDialog.close();
            state.tab = "services";
            void act({ op: "logout" });
          }, "button danger");
          connItems.push(createSettingsItem({
            title: t("account"),
            sub: `${state.status.member} · ${serverHost(state.status.server)}`,
            monoSub: true,
            control: logoutBtn,
          }));
        }

        if (state.status.device_name) {
          const devOsEl = osBadge(state.status.device_os, { fallback: "device", local: true, prefix: t("badge_local") });
          const shortId = state.status.machine_id ? `#${state.status.machine_id.slice(0, 6)}` : "";
          const devSub = el(
            "span",
            "settings-device-sub",
            ...(devOsEl ? [devOsEl] : []),
            el("span", "settings-device-name", state.status.device_name),
            ...(shortId ? [el("span", "mono muted", shortId)] : []),
          );
          connItems.push(createSettingsItem({
            title: t("current_device"),
            sub: devSub,
            control: button(t("rename_device"), () => openRenameDevice(state.status?.device_name ?? ""), "button"),
          }));
        }

        const connSeg = el("div", "segmented");
        for (const [val, key] of [[true, "connect_auto"], [false, "connect_manual"]] as const) {
          const btn = button(t(key), () => {
            if (pendingAutoConnect !== null || prefAutoConnect === val) return;
            pendingAutoConnect = val;
            redraw();
            void request({ op: "set_preferences", auto_connect: val }, false)
              .then((next) => { pendingAutoConnect = null; state.status = next; render(); if (settingsDialog.open) redraw(); })
              .catch(() => {
                pendingAutoConnect = null;
                if (settingsDialog.open) redraw();
              });
          }, val === prefAutoConnect ? "active" : "");
          btn.disabled = pendingAutoConnect !== null;
          btn.setAttribute("aria-pressed", String(val === prefAutoConnect));
          connSeg.append(btn);
        }
        connItems.push(createSettingsItem({ title: t("on_launch_connect"), control: connSeg }));

        const shareSeg = el("div", "segmented");
        for (const [val, key] of [[true, "restore_same_net"], [false, "restore_off"]] as const) {
          const btn = button(t(key), () => {
            if (pendingAutoShare !== null || prefAutoShare === val) return;
            pendingAutoShare = val;
            redraw();
            void request({ op: "set_preferences", auto_share: val }, false)
              .then((next) => { pendingAutoShare = null; state.status = next; render(); if (settingsDialog.open) redraw(); })
              .catch(() => {
                pendingAutoShare = null;
                if (settingsDialog.open) redraw();
              });
          }, val === prefAutoShare ? "active" : "");
          btn.disabled = pendingAutoShare !== null;
          btn.setAttribute("aria-pressed", String(val === prefAutoShare));
          shareSeg.append(btn);
        }
        connItems.push(createSettingsItem({ title: t("restore_shares"), control: shareSeg }));

        const backupSeg = el("div", "segmented");
        for (const [val, key] of [[true, "backup_on"], [false, "backup_off"]] as const) {
          const btn = button(t(key), () => {
            if (pendingCloudBackup !== null || prefCloudBackup === val) return;
            pendingCloudBackup = val;
            redraw();
            void request({ op: "set_preferences", cloud_backup: val }, false)
              .then((next) => { pendingCloudBackup = null; state.status = next; render(); if (settingsDialog.open) redraw(); })
              .catch(() => {
                pendingCloudBackup = null;
                if (settingsDialog.open) redraw();
              });
          }, val === prefCloudBackup ? "active" : "");
          btn.disabled = pendingCloudBackup !== null;
          btn.setAttribute("aria-pressed", String(val === prefCloudBackup));
          backupSeg.append(btn);
        }
        connItems.push(createSettingsItem({ title: t("cloud_backup"), control: backupSeg }));

        const profiles = visibleBackupProfiles();
        if (state.status.member && profiles.length) {
          const first = profiles[0]!;
          const counts = t("backup_summary")
            .replace("{shares}", String(first.shares.length))
            .replace("{forwards}", String(first.forwards.length));
          connItems.push(createSettingsItem({
            title: t("rule_backups_title"),
            sub: counts,
            control: button(t("rule_backups_open"), () => openRuleBackupsDialog(), "button"),
          }));
        }

        if (connItems.length) {
          list.push({ id: "connection", label: t("settings_tab_connection"), items: connItems });
        }
      }

      const ver = state.appVersion ? `${t("brand")} v${state.appVersion}` : t("brand");
      const upd = buildSettingsUpdateControl(redraw);
      list.push({
        id: "about",
        label: t("settings_tab_about"),
        items: [createSettingsItem({
          title: ver,
          titleAttrs: { "data-app-version": "1" },
          sub: upd.sub || null,
          badSub: upd.badSub,
          control: upd.control,
        })],
      });

      return list;
    },
  });
}
