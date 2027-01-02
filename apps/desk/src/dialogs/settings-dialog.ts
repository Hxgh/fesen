import { invoke } from "@tauri-apps/api/core";
import { failure, i18n, t } from "../i18n";
import { createIconButton, osBadge } from "../../../../packages/ui/icons.js";
import { groupByHost, normalizeScope, singleIp } from "../../../../packages/ui/host-card.js";
import { closePopoverMenu, openPopoverPanel } from "../../../../packages/ui/popover.js";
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
import type { CloseBehavior, DeviceProfile, RoutingStatus, Share } from "../model/types";
import { button, el, field, notify, str, submit, tool } from "../ui/dom";
import { currentWinSize, getCloseBehavior, getHeaderStyle, isWinSizeDefault, resetDesktopWindowSize, setHeaderStyle, syncCloseBehavior } from "../ui/window";
import { customize } from "./access-dialog";
import { refreshDiagI18n } from "./diag-dialog";
import { refreshSiteDialogI18n } from "./site-dialog";
import { buildSettingsUpdateControl, syncUpdateUi } from "./update-dialog";

let redrawSettingsFooter: (() => void) | null = null;

export function refreshSettingsIfOpen() {
  if (settingsDialog.open) redrawSettingsFooter?.();
}

type LanPermission = "unneeded" | "granted" | "prompt" | "prompt-with-rationale" | "denied" | "unknown";
let lanPermission: LanPermission | undefined;
let checkingLan = false;
let recheckLan = false;

type BatteryStatus = "unrestricted" | "restricted" | "unknown";
let batteryStatus: BatteryStatus | undefined;
let checkingBattery = false;
let recheckBattery = false;

interface NoticeItem {
  title: string;
  desc: string;
  action: string;
  onAction: () => void;
}

function activeNotices(): NoticeItem[] {
  if (desktop) return [];
  const items: NoticeItem[] = [];
  if (lanPermission && lanPermission !== "unneeded" && lanPermission !== "granted") {
    items.push({
      title: t("lan_permission"),
      desc: lanReason(),
      action: lanAction(),
      onAction: () => void checkLocalNetwork(true),
    });
  }
  if (batteryStatus === "restricted") {
    items.push({
      title: t("bg_keepalive"),
      desc: t("bg_keepalive_reason"),
      action: t("bg_keepalive_allow"),
      onAction: () => void checkBatteryOptimization(true),
    });
  }
  return items;
}

export const noticeTrigger = createIconButton({
  icon: "alert",
  title: "",
  variant: "solid",
  size: "lg",
  className: "notice-trigger",
  onClick: () => {
    const items = activeNotices();
    if (!items.length) {
      closePopoverMenu();
      return;
    }
    const list = el(
      "div",
      "notice-popover-list",
      ...items.map((item) => el(
        "div",
        "notice-popover-item",
        el(
          "div",
          "notice-popover-head",
          el("span", "state-dot warn", item.title),
          button(item.action, () => {
            closePopoverMenu();
            item.onAction();
          }, "button sm"),
        ),
        el("p", "notice-popover-desc", item.desc),
      )),
    );
    openPopoverPanel(noticeTrigger, list, noticeTrigger.title);
  },
});
noticeTrigger.setAttribute("data-notice-btn", "1");
noticeTrigger.setAttribute("aria-haspopup", "dialog");
noticeTrigger.setAttribute("aria-expanded", "false");
noticeTrigger.hidden = true;

export function syncNoticeTrigger() {
  const items = activeNotices();
  noticeTrigger.hidden = items.length === 0;
  if (!items.length) {
    if (noticeTrigger.getAttribute("aria-expanded") === "true") closePopoverMenu();
    noticeTrigger.title = "";
    noticeTrigger.setAttribute("aria-label", "");
    return;
  }
  const label = items.map((item) => item.title).join(" · ");
  noticeTrigger.title = label;
  noticeTrigger.setAttribute("aria-label", label);
}

export async function checkBatteryOptimization(request = false) {
  if (desktop) return;
  if (checkingBattery) {
    if (!request) recheckBattery = true;
    return;
  }
  checkingBattery = true;
  let next: BatteryStatus;
  try {
    const raw = await invoke<string>("battery_optimization", {
      request: request && batteryStatus !== "unknown",
    });
    next = raw === "unrestricted" || raw === "restricted" ? raw : "unknown";
  } catch {
    next = "unknown";
    if (request) notify(t("bg_keepalive_check_failed"), true);
  } finally {
    checkingBattery = false;
  }
  if (batteryStatus !== next) {
    batteryStatus = next;
    syncNoticeTrigger();
    refreshSettingsIfOpen();
  }
  if (recheckBattery) {
    recheckBattery = false;
    void checkBatteryOptimization();
  }
}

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
    syncNoticeTrigger();
    refreshSettingsIfOpen();
    if (state.status?.member) render(true);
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
  let autostartSupported: boolean | null = null;
  let autoStartGen = 0;
  let autoStartError = false;
  let pendingAutoConnect: boolean | null = null;
  let pendingAutoShare: boolean | null = null;
  let pendingCloudBackup: boolean | null = null;
  let pendingDefaultScope: "group" | "self" | null = null;
  let routing: RoutingStatus | undefined;
  let routingError = "";
  let checking = false;
  let changing: "install" | "uninstall" | undefined;
  let closed = false;

  async function checkRouting() {
    if (closed || changing || checking || !settingsDialog.open) return;
    checking = true;
    refreshSettingsIfOpen();
    try {
      routing = await invoke<RoutingStatus>("routing_status");
    } catch (error) {
      routing = undefined;
      routingError = failure(error);
    } finally {
      checking = false;
      if (!closed) refreshSettingsIfOpen();
    }
  }

  async function changeRouting(action: "install" | "uninstall") {
    if (changing || checking || state.busy) return;
    changing = action;
    state.busy = true;
    routingError = "";
    refreshSettingsIfOpen();
    try {
      await invoke(action === "install" ? "install_routing" : "uninstall_routing");
    } catch (error) {
      routingError = failure(error);
      if (closed) notify(routingError, true);
    } finally {
      try {
        state.status = await request({ op: "status", ui: true }, false);
        state.message = "";
      } catch (error) {
        routingError ||= failure(error);
      }
      state.busy = false;
      changing = undefined;
      render(true);
      await checkRouting();
    }
  }

  function routingSection() {
    const mode = routing?.state ?? (routingError ? "failed" : undefined);
    const ready = mode === "ready" || mode === "active";
    const disabled = !!changing || checking || state.busy;
    const action = button(t(checking ? "checking_updates" : "routing_recheck"), () => {
      routingError = "";
      void checkRouting();
    }, "button");
    action.dataset.settingFocus = "routing-recheck";
    action.disabled = disabled;
    const tone = ready ? "good" : mode === "outdated" ? "warn" : mode === "failed" ? "bad" : "";
    const dot = el("span", `state-dot ${tone}`, mode ? t(`routing_${mode}`) : t("checking_updates"));
    const uninstall = button(t(changing === "uninstall" ? "routing_removing" : "routing_uninstall"), () => {
      edit(t("routing_confirm"), submit(t("routing_uninstall"), "danger"), () => {
        editor.close();
        void changeRouting("uninstall");
      }, el("p", "", t("routing_confirm_detail")));
    }, "button danger");
    uninstall.disabled = disabled;
    uninstall.dataset.settingFocus = "routing-uninstall";
    const install = button(t(changing === "install" ? "routing_installing" : mode === "outdated"
      ? "routing_update_helper" : mode === "failed" ? "routing_reinstall" : "routing_install"),
      () => void changeRouting("install"), "button primary");
    install.disabled = disabled;
    install.dataset.settingFocus = "routing-install";
    const items = [createSettingsItem({
      title: t("routing_helper"),
      sub: mode && !ready ? dot : null,
      control: !mode || ready ? dot : install,
    })];
    if (ready) {
      items.push(createSettingsItem({ title: t("routing_mode"), sub: t("routing_addresses"), monoSub: true, control: uninstall }));
    } else if (mode === "not_installed") {
      items.push(remoteAccessItem());
    }
    const note = routingError ? el("div", "settings-note is-bad", routingError)
      : mode === "not_installed" ? el("div", "settings-note", t("routing_intro"))
      : ready && !routing?.dns_ready ? el("div", "settings-note is-warn", t("routing_dns_busy")) : null;
    return { id: "routing", label: t("routing_title"), icon: "shield", action: mode === "outdated" ? uninstall : action, note, items };
  }

  if (desktop) {
    const loadGen = autoStartGen;
    void invoke<boolean>("autostart_supported")
      .then((supported) => {
        if (loadGen !== autoStartGen) return;
        autostartSupported = supported;
        if (settingsDialog.open) redrawSettingsFooter?.();
      })
      .catch(() => {
        if (loadGen !== autoStartGen) return;
        autostartSupported = true;
        if (settingsDialog.open) redrawSettingsFooter?.();
      });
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
      ++autoStartGen;
      redrawSettingsFooter = null;
    },
    t: (k) => t(k as Parameters<typeof t>[0]),
    theme,
    scale,
    i18n,
    onLocaleChange: () => {
      syncUpdateUi();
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
      const prefDefaultScope: "group" | "self" = pendingDefaultScope
        ?? (normalizeScope(state.status?.default_scope).mode === "self" ? "self" : "group");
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
          syncUpdateUi();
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
        if (batteryStatus) {
          const granted = batteryStatus === "unrestricted";
          const control = granted
            ? el("span", "state-dot good", t("bg_keepalive_granted"))
            : button(
              t(batteryStatus === "unknown" ? "routing_recheck" : "bg_keepalive_allow"),
              () => void checkBatteryOptimization(true),
            );
          control.dataset.settingFocus = "battery-keepalive";
          generalItems.push(createSettingsItem({
            title: t("bg_keepalive"),
            sub: granted ? null : el("span", "", t(batteryStatus === "unknown" ? "bg_keepalive_check_failed" : "bg_keepalive_reason")),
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
            sub: t("header_style_sub"),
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

        const behaviorItems: HTMLElement[] = [];

        if (mac) {
          behaviorItems.push(createSettingsItem({
            title: t("on_window_close"),
            sub: saveError
              ? t("menu_save_failed")
              : t(currentBehavior === "quit" ? "close_quit_sub" : "close_to_tray_sub"),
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

        const autoStartReady = prefAutoStart !== null && autostartSupported === true;
        behaviorItems.push(createSettingsItem({
          title: t("auto_start"),
          sub: autoStartError
            ? t("auto_start_save_failed")
            : autostartSupported === false
              ? t("autostart_uninstalled")
              : mac && currentBehavior === "quit"
                ? t("auto_start_sub_window")
                : t(mac ? "auto_start_sub_mac" : "auto_start_sub"),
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
        }));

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
          createSettingsItem({
            title: t("scope_default_label"),
            sub: t("scope_default_hint"),
            control: createSelectControl({
              label: t("scope_default_label"),
              value: prefDefaultScope,
              focusKey: "default_scope",
              options: [
                ["group", t("scope_group")],
                ["self", t("scope_self")],
              ],
              onChange: (next) => {
                const mode: "group" | "self" = next === "self" ? "self" : "group";
                if (pendingDefaultScope !== null || prefDefaultScope === mode) return;
                pendingDefaultScope = mode;
                redraw();
                void request({ op: "set_preferences", default_scope: { mode } }, false)
                  .then((reply) => {
                    pendingDefaultScope = null;
                    state.status = reply;
                    render();
                    if (settingsDialog.open) redraw();
                  })
                  .catch(() => {
                    pendingDefaultScope = null;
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
    void checkRouting();
  }
}
