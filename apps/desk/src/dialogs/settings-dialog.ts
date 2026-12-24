import { invoke } from "@tauri-apps/api/core";
import { failure, i18n, t } from "../i18n";
import { icon, osBadge } from "../../../../packages/ui/icons.js";
import { groupByHost, singleIp } from "../../../../packages/ui/host-card.js";
import { closePopoverMenu } from "../../../../packages/ui/popover.js";
import {
  createGeneralSettingsItems,
  createSelectControl,
  createSettingsItem,
  createSwitchControl,
  openSettingsModal,
} from "../../../../packages/ui/settings.js";
import { act, edit, editor, render, request, scale, serverHost, settingsDialog, showDialog, syncBrand, theme } from "../app/runtime";
import { RELEASES_PAGE_URL, openUpdateReleaseUrl } from "../app/updater";
import { invalidateProbes } from "../model/probes";
import { desktop, labelFor, mac, serviceKey, state } from "../model/state";
import { endpoint, sortRemoteServices, sourceText } from "../model/net";
import type { CloseBehavior, DeviceProfile, ExtensionStatus, Share } from "../model/types";
import { button, el, field, notify, str, submit, tool } from "../ui/dom";
import { currentWinSize, getCloseBehavior, getHeaderStyle, isWinSizeDefault, resetDesktopWindowSize, setHeaderStyle, syncCloseBehavior } from "../ui/window";
import { customize } from "./access-dialog";
import { refreshDiagI18n } from "./diag-dialog";
import { refreshSiteDialogI18n } from "./site-dialog";
import { buildSettingsUpdateControl } from "./update-dialog";

let redrawSettingsFooter: (() => void) | null = null;

export function refreshSettingsIfOpen() {
  if (settingsDialog.open) redrawSettingsFooter?.();
}

type LanPermission = "unneeded" | "granted" | "prompt" | "prompt-with-rationale" | "denied" | "unknown";
let lanPermission: LanPermission | undefined;
let checkingLan = false;
let recheckLan = false;

export async function checkLocalNetwork(request = false) {
  if (desktop || lanPermission === "unneeded") return;
  if (checkingLan) {
    // Returning from system settings can race with the permission callback.
    if (!request) recheckLan = true;
    return;
  }
  checkingLan = true;
  let next: LanPermission;
  try {
    next = await invoke<LanPermission>("local_network_permission", {
      request: request && lanPermission !== "unknown",
    });
  } catch {
    next = "unknown";
    if (request) notify(t("lan_check_failed"), true);
  } finally {
    checkingLan = false;
  }
  if (lanPermission !== next) {
    if (next !== "unneeded") invalidateProbes();
    lanPermission = next;
    refreshSettingsIfOpen();
    // A permission check must never rebuild a sign-in form in progress.
    if (state.status?.member) render(true);
    else syncLanNotice(document.querySelector(".signin"));
  }
  if (recheckLan) {
    recheckLan = false;
    void checkLocalNetwork();
  }
}

function lanAction() {
  if (lanPermission === "unknown") return t("routing_recheck");
  return t(lanPermission === "denied" ? "system_settings" : "lan_allow");
}

function lanReason() {
  if (lanPermission === "unknown") return t("lan_check_failed");
  if (lanPermission === "prompt-with-rationale") return t("lan_limited");
  return t(lanPermission === "denied" ? "lan_settings" : "lan_reason");
}

export function syncLanNotice(host: Element | null) {
  if (desktop || !host) return;
  host.querySelector("[data-lan-notice]")?.remove();
  if (!lanPermission || lanPermission === "unneeded" || lanPermission === "granted") return;
  const notice = button("", () => void checkLocalNetwork(true), "routing-note is-action");
  notice.dataset.lanNotice = "1";
  notice.append(
    el("span", "state-dot warn", lanReason()),
    el("span", "", lanAction(), icon("chevron")),
  );
  host.append(notice);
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

function remoteAccessItem() {
  const data = state.status;
  let hint = t("routing_forward_hint");
  let control: HTMLElement;
  if (!data?.member) {
    const caption = !data ? t("open") : !data.server || state.joining ? t("join_group") : t("login");
    control = button(caption, () => {
      settingsDialog.close();
      if (!state.status) void act({ op: "attach" });
    });
  } else if (!data.online) {
    control = data.running ? el("span", "state-dot", t("connecting_now"))
      : button(t("connect_now"), () => {
        settingsDialog.close();
        void act({ op: "start" });
      });
  } else if (!data.services.length) {
    hint = t("routing_no_remote");
    control = el("span", "state-dot", t("no_services"));
  } else {
    control = createSelectControl({
      label: t("routing_choose_service"),
      focusKey: "routing-service",
      value: "",
      options: [
        ["", t("routing_choose_service")],
        ...sortRemoteServices(data.services, data).map((service): [string, string] => {
          const name = labelFor(service.id, data)?.remark || service.name;
          const source = sourceText(service, data.member).text;
          return [serviceKey(service), [source, name, endpoint(service.rules.ips, service.rules.ports)].filter(Boolean).join(" · ")];
        }),
      ],
      onChange: (key) => {
        if (!key) return;
        const current = state.status;
        const service = current?.services.find((s) => serviceKey(s) === key);
        if (!current?.online || !service) {
          refreshSettingsIfOpen();
          return;
        }
        settingsDialog.close();
        customize(service, labelFor(service.id, current), false, true);
      },
    });
  }
  return createSettingsItem({ title: t("routing_remote"), sub: el("span", "", hint), control });
}

export function openSettings(initialSection?: string) {
  closePopoverMenu();
  let currentBehavior = getCloseBehavior();
  let saveError = false;
  let prefAutoStart: boolean | null = null;
  let autoStartGen = 0;
  let autoStartError = false;
  let pendingAutoConnect: boolean | null = null;
  let pendingAutoShare: boolean | null = null;
  let pendingCloudBackup: boolean | null = null;
  let extStatus: ExtensionStatus | undefined;
  let extError = "";
  let checking = false;
  let enabling = false;
  let closed = false;
  let generation = 0;
  const timers: number[] = [];

  function scheduleChecks() {
    timers.splice(0).forEach((timer) => window.clearTimeout(timer));
    for (const delay of [250, 900, 1800]) {
      timers.push(window.setTimeout(() => void checkRouting(), delay));
    }
  }

  function recheckOnReturn() {
    if (closed || !settingsDialog.open || extStatus?.state === "unsigned") return;
    void checkRouting();
    scheduleChecks();
  }

  async function checkRouting(manual = false) {
    if (closed || enabling || !settingsDialog.open || extStatus?.state === "unsigned") return;
    const gen = ++generation;
    if (manual) {
      checking = true;
      refreshSettingsIfOpen();
    }
    try {
      const ext = await invoke<ExtensionStatus>("extension_status");
      if (gen !== generation) return;
      extStatus = ext;
      extError = "";
      if (ext.state === "active" && !state.busy && (!state.status || state.status.system_routing === false)) {
        try {
          const next = await request(state.status ? { op: "status", ui: true } : { op: "attach" }, false);
          if (gen !== generation || state.busy) return;
          state.status = next;
          state.message = "";
          render(true);
        } catch {
          // Keep the verified extension status if the core IPC is still warming up.
        }
      }
    } catch (error) {
      if (gen === generation) extError = failure(error);
    } finally {
      if (gen === generation) {
        checking = false;
        refreshSettingsIfOpen();
      }
    }
  }

  async function enableRouting() {
    if (enabling || state.busy) return;
    ++generation;
    enabling = true;
    checking = false;
    extError = "";
    refreshSettingsIfOpen();
    // act owns the busy guard, launch=true, status/message and main view render.
    await act({ op: "attach" });
    enabling = false;
    if (closed) return;
    await checkRouting();
    if (closed) return;
    if (extStatus?.state === "needs_approval") scheduleChecks();
    else if (state.message && (!extStatus || ["ready", "active", "needs_setup"].includes(extStatus.state))) {
      extError = failure(state.message);
      refreshSettingsIfOpen();
    }
  }

  function routingSection() {
    const ext = extStatus;
    const mode = ext?.state;
    if (mode === "unsigned") {
      return {
        id: "routing", label: t("routing_title"), icon: "shield",
        items: [
          createSettingsItem({
            title: t("routing_extension"),
            sub: el("span", "", t("routing_note_unsigned")),
            control: el("span", "state-dot", t("routing_unsigned")),
          }),
          remoteAccessItem(),
        ],
      };
    }
    const action = button(t(checking ? "checking_updates" : "routing_recheck"),
      () => void checkRouting(true), "button ghost");
    action.dataset.settingFocus = "routing-recheck";
    action.disabled = checking || enabling;
    const tone = mode === "active" || mode === "ready" ? "good"
      : mode === "bad_location" || mode === "failed" ? "bad"
      : mode && mode !== "needs_setup" ? "warn" : "";
    const label = mode ? t(`routing_${mode}`) : extError || t("checking_updates");
    const dot = el("span", `state-dot ${tone}`, label);
    let control: HTMLElement = dot;
    let note: HTMLElement | null = null;
    const openPane = async () => {
      try {
        await invoke("open_extension_settings", { pane: ext?.settings_pane });
        recheckOnReturn();
      } catch (error) {
        if (closed) return;
        extError = failure(error);
        refreshSettingsIfOpen();
      }
    };
    if (ext?.signed && (ext.can_enable || (mode === "ready" && !state.status))) {
      const enable = button(t(enabling ? "routing_enabling" : mode === "failed" ? "routing_retry" : "enable_extension"),
        () => void enableRouting(), "button primary");
      enable.dataset.settingFocus = "routing-enable";
      enable.disabled = enabling || checking || state.busy;
      control = enable;
    }
    if (mode && mode !== "active" && mode !== "ready") {
      const cls = tone === "bad" ? "is-bad" : tone === "warn" ? "is-warn" : "";
      note = el("div", `settings-note ${cls}`, el("span", "", t(`routing_note_${mode}`)));
      if (ext?.signed && ext.can_open_settings && ext.settings_pane) {
        const primary = mode === "needs_approval";
        const open = button(t("system_settings"), () => void openPane(), primary ? "button primary" : "button");
        open.dataset.settingFocus = "routing-settings";
        open.disabled = enabling;
        if (primary) control = open;
        else {
          note.classList.add("settings-note-row");
          note.append(open);
        }
      }
    }
    if (extError && mode) {
      note ??= el("div", "settings-note is-bad");
      note.append(el("div", "", extError));
    }
    const routed = state.status ? state.status.system_routing !== false : mode === "active";
    const local = state.status?.system_routing === false;
    const access = routed ? t("routing_title") : local ? t("routing_forward")
      : mode === "ready" ? t("routing_ready") : !mode && !extError ? t("checking_updates") : t("routing_needs_setup");
    const accessTone = routed || mode === "ready" ? "good" : local ? "warn" : "";
    return {
      id: "routing", label: t("routing_title"), icon: "shield", action, note,
      items: [
        createSettingsItem({ title: t("routing_extension"), sub: control === dot ? null : dot, control }),
        createSettingsItem({
          title: t("routing_mode"),
          sub: routed ? el("span", "", t("routing_addresses")) : local ? el("span", "", t("routing_forward_sub")) : null,
          monoSub: routed,
          control: el("span", `state-dot ${accessTone}`.trim(), access),
        }),
      ],
    };
  }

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
    initialSection,
    onSectionSelect: (id) => { if (mac && id === "routing") void checkRouting(); },
    onClose: () => {
      closed = true;
      ++generation;
      ++autoStartGen;
      redrawSettingsFooter = null;
      window.removeEventListener("focus", recheckOnReturn);
      timers.forEach((timer) => window.clearTimeout(timer));
    },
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
      type SectionEntry = {
        id: string;
        label: string;
        icon: string;
        action?: HTMLElement;
        note?: HTMLElement | null;
        items?: HTMLElement[];
        groups?: Array<{ title?: string; items: HTMLElement[] }>;
      };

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

      if (!desktop) {
        if (lanPermission && lanPermission !== "unneeded") {
          const granted = lanPermission === "granted";
          const control = granted ? el("span", "state-dot good", t("lan_granted"))
            : button(lanAction(), () => void checkLocalNetwork(true));
          control.dataset.settingFocus = "local-network";
          generalItems.push(createSettingsItem({
            title: t("lan_permission"),
            sub: granted ? null : el("span", "", lanReason()),
            control,
          }));
        }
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
        tileBtn.dataset.settingFocus = "quick-tile";
        generalItems.push(createSettingsItem({
          title: t("quick_tile"),
          control: tileBtn,
        }));
      }

      const list: SectionEntry[] = [
        { id: "general", label: t("settings_tab_general"), icon: "sliders", items: generalItems },
      ];

      if (desktop) {
        const sz = currentWinSize();
        const resetBtn = button(t("reset_window"), () => void resetDesktopWindowSize(settingsDialog), "button");
        resetBtn.setAttribute("data-win-size-reset", "1");
        resetBtn.dataset.settingFocus = "window-reset";
        resetBtn.disabled = isWinSizeDefault();

        const windowItems: HTMLElement[] = [
          createSettingsItem({
            title: t("header_style"),
            control: createSelectControl({
              label: t("header_style"),
              value: getHeaderStyle(),
              focusKey: "header_style",
              options: [
                ["standard", t("header_standard")],
                ["compact", t("header_compact")],
              ],
              onChange: (next) => {
                const style = next === "compact" ? "compact" : "standard";
                if (getHeaderStyle() === style) return;
                void setHeaderStyle(style);
                redraw();
              },
            }),
          }),
          createSettingsItem({
            title: t("window_size"),
            sub: `${sz.w} × ${sz.h}`,
            monoSub: true,
            subAttrs: { "data-win-size-val": "1" },
            control: resetBtn,
          }),
        ];

        const autoStartReady = prefAutoStart !== null;
        const behaviorItems: HTMLElement[] = [
          createSettingsItem({
            title: t("auto_start"),
            sub: autoStartError ? t("auto_start_save_failed") : null,
            badSub: autoStartError,
            control: createSwitchControl({
              checked: prefAutoStart === true,
              label: t("auto_start"),
              disabled: !autoStartReady,
              focusKey: "auto_start",
              onToggle: (next) => {
                if (!autoStartReady || prefAutoStart === next) return;
                const prev = prefAutoStart;
                const gen = ++autoStartGen;
                prefAutoStart = next;
                autoStartError = false;
                redraw();
                void invoke<boolean>("auto_start_setting", { enabled: next })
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
              },
            }),
          }),
        ];

        if (mac) {
          behaviorItems.push(createSettingsItem({
            title: t("on_window_close"),
            sub: saveError ? t("menu_save_failed") : null,
            badSub: saveError,
            control: createSelectControl({
              label: t("on_window_close"),
              value: currentBehavior,
              focusKey: "close_behavior",
              options: [
                ["tray", t("close_to_tray")],
                ["quit", t("close_quit")],
              ],
              onChange: (next) => {
                const behavior: CloseBehavior = next === "quit" ? "quit" : "tray";
                if (currentBehavior === behavior) return;
                currentBehavior = behavior;
                saveError = false;
                void syncCloseBehavior(behavior).then((ok) => {
                  saveError = !ok;
                  if (settingsDialog.open) redraw();
                });
                redraw();
              },
            }),
          }));
        }

        list.push({
          id: "window",
          label: t("settings_tab_window"),
          icon: "window",
          groups: [
            { title: t("settings_group_window"), items: windowItems },
            { title: t("settings_group_behavior"), items: behaviorItems },
          ],
        });
      }

      if (mac) list.push(routingSection());

      if (loggedIn && state.status) {
        const connectItems: HTMLElement[] = [
          createSettingsItem({
            title: t("on_launch_connect"),
            control: createSwitchControl({
              checked: prefAutoConnect,
              label: t("on_launch_connect"),
              disabled: pendingAutoConnect !== null,
              focusKey: "auto_connect",
              onToggle: (next) => {
                if (pendingAutoConnect !== null || prefAutoConnect === next) return;
                pendingAutoConnect = next;
                redraw();
                void request({ op: "set_preferences", auto_connect: next }, false)
                  .then((reply) => { pendingAutoConnect = null; state.status = reply; render(); if (settingsDialog.open) redraw(); })
                  .catch(() => {
                    pendingAutoConnect = null;
                    if (settingsDialog.open) redraw();
                  });
              },
            }),
          }),
          createSettingsItem({
            title: t("restore_shares"),
            control: createSwitchControl({
              checked: prefAutoShare,
              label: t("restore_shares"),
              disabled: pendingAutoShare !== null,
              focusKey: "auto_share",
              onToggle: (next) => {
                if (pendingAutoShare !== null || prefAutoShare === next) return;
                pendingAutoShare = next;
                redraw();
                void request({ op: "set_preferences", auto_share: next }, false)
                  .then((reply) => { pendingAutoShare = null; state.status = reply; render(); if (settingsDialog.open) redraw(); })
                  .catch(() => {
                    pendingAutoShare = null;
                    if (settingsDialog.open) redraw();
                  });
              },
            }),
          }),
        ];

        const backupItems: HTMLElement[] = [
          createSettingsItem({
            title: t("cloud_backup"),
            control: createSwitchControl({
              checked: prefCloudBackup,
              label: t("cloud_backup"),
              disabled: pendingCloudBackup !== null,
              focusKey: "cloud_backup",
              onToggle: (next) => {
                if (pendingCloudBackup !== null || prefCloudBackup === next) return;
                pendingCloudBackup = next;
                redraw();
                void request({ op: "set_preferences", cloud_backup: next }, false)
                  .then((reply) => { pendingCloudBackup = null; state.status = reply; render(); if (settingsDialog.open) redraw(); })
                  .catch(() => {
                    pendingCloudBackup = null;
                    if (settingsDialog.open) redraw();
                  });
              },
            }),
          }),
        ];

        const profiles = visibleBackupProfiles();
        if (state.status.member && profiles.length) {
          const first = profiles[0]!;
          const counts = t("backup_summary")
            .replace("{shares}", String(first.shares.length))
            .replace("{forwards}", String(first.forwards.length));
          const viewBtn = button(t("rule_backups_open"), () => openRuleBackupsDialog(), "button");
          viewBtn.dataset.settingFocus = "rule-backups";
          backupItems.push(createSettingsItem({
            title: t("rule_backups_title"),
            sub: counts,
            control: viewBtn,
          }));
        }

        list.push({
          id: "connection",
          label: t("settings_tab_connection"),
          icon: "server",
          groups: [
            { title: t("settings_group_connect"), items: connectItems },
            { title: t("settings_group_backups"), items: backupItems },
          ],
        });

        const accountItems: HTMLElement[] = [];
        if (state.status.member && state.status.server) {
          const logoutBtn = button(t("logout"), () => {
            settingsDialog.close();
            state.tab = "services";
            void act({ op: "logout" });
          });
          logoutBtn.dataset.settingFocus = "logout";
          accountItems.push(createSettingsItem({
            title: t("account_label"),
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
          const renameBtn = button(t("rename_device"), () => openRenameDevice(state.status?.device_name ?? ""), "button");
          renameBtn.dataset.settingFocus = "rename-device";
          accountItems.push(createSettingsItem({
            title: t("current_device"),
            sub: devSub,
            control: renameBtn,
          }));
        }

        if (accountItems.length) {
          list.push({
            id: "account",
            label: t("settings_tab_account"),
            icon: "user",
            items: accountItems,
          });
        }
      }

      const ver = state.appVersion ? `${t("brand")} v${state.appVersion}` : t("brand");
      const upd = buildSettingsUpdateControl();
      const releaseBtn = button(t("about_open_github"), () => void openUpdateReleaseUrl(RELEASES_PAGE_URL), "button");
      releaseBtn.dataset.settingFocus = "open-github";
      list.push({
        id: "about",
        label: t("settings_tab_about"),
        icon: "info",
        items: [
          createSettingsItem({
            title: ver,
            titleAttrs: { "data-app-version": "1" },
            sub: upd.badSub ? el("span", "", upd.sub) : upd.sub || null,
            monoSub: state.update.status === "downloading" || state.update.status === "paused",
            subAttrs: { "data-update-status": "1" },
            badSub: upd.badSub,
            control: upd.control,
          }),
          createSettingsItem({
            title: t("about_release_page"),
            sub: "github.com/Hxgh/fesen/releases",
            monoSub: true,
            control: releaseBtn,
          }),
        ],
      });

      return list;
    },
  });
  if (mac) {
    window.addEventListener("focus", recheckOnReturn);
    void checkRouting();
  }
}
