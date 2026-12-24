import { failure, t } from "../i18n";
import { createIconButton } from "../../../../packages/ui/icons.js";
import { singleIp, singleSpan } from "../../../../packages/ui/host-card.js";
import { editor, render, request, switchForwardPort } from "../app/runtime";
import { effectiveKind, endpoint, kindBadgeText, sourceText, toInt, toIp } from "../model/net";
import { forwardFor, forwardsOfService, labelFor, state } from "../model/state";
import type { Label, Offering } from "../model/types";
import { button, dialogHeader, el, notify } from "../ui/dom";

function normalizeAliasPreview(raw: string): string {
  const clean = raw.trim().replace(/\.+$/, "").toLowerCase();
  if (!clean) return "";
  return clean.endsWith(".fesen") ? clean : `${clean}.fesen`;
}

export function customize(
  service: Offering,
  label: Label | undefined,
  routing: boolean,
  focusPort = false,
  pending?: { ip: string; port: number; onReady: () => void },
) {
  const existingFwds = forwardsOfService(service.id, state.status);
  const fixedIp = singleIp(service);
  const single = fixedIp !== null && singleSpan(service.rules.ports);
  const target = pending ?? (single ? { ip: fixedIp, port: service.rules.ports[0]!.start } : null);
  const firstFwd = target ? forwardFor(service.id, target.ip, target.port, state.status) : existingFwds[0];
  let remarkVal = label?.remark ?? "";
  let targetIpVal = target?.ip ?? fixedIp ?? firstFwd?.target_ip ?? service.rules.ips[0]?.start ?? "";
  let targetPortVal = String(target?.port ?? firstFwd?.target_port ?? service.rules.ports[0]?.start ?? "");
  let localPortVal = firstFwd ? String(firstFwd.local_port) : "";
  let aliasVal = (label?.alias ?? "").replace(/\.fesen\.?$/i, "");
  let aliasIpVal = fixedIp ?? label?.ip ?? service.rules.ips[0]?.start ?? "";
  let conflictPort: number | null = firstFwd?.error === "conflict" ? firstFwd.local_port : null;
  let suggestedPort: number | null = firstFwd?.suggested_port ?? null;
  let localError = "";
  // The target picker and this form share a dialog; a queued close event can belong to the picker.
  let form: HTMLFormElement;
  const isCurrent = () => editor.open && editor.firstElementChild === form;
  let suggestion = 0;

  const clearPortErr = () => {
    ++suggestion;
    localError = "";
    conflictPort = null;
  };

  async function suggestFree(preferred?: number) {
    const gen = ++suggestion;
    try {
      const reply = await request({ op: "suggest_local_port", preferred }, false);
      if (gen !== suggestion || !isCurrent()) return;
      if (!reply.suggested_port) throw "conflict";
      localPortVal = String(reply.suggested_port);
      clearPortErr();
    } catch (error) {
      if (gen !== suggestion || !isCurrent()) return;
      localError = failure(error);
    }
    draw();
  }

  function draw() {
    const header = dialogHeader(t("access_settings"), () => { if (!state.busy) editor.close(); });
    const body = el("div", "dialog-body");

    const src = sourceText(service, state.status?.member ?? null, true);
    const svcEndpoint = pending ? `${pending.ip}:${pending.port}` : endpoint(service.rules.ips, service.rules.ports);
    const kind = effectiveKind(service);
    body.append(el(
      "div",
      "confirm-card",
      el(
        "div",
        "confirm-head",
        el("span", "confirm-addr", svcEndpoint),
        el("span", "proto-tag", kindBadgeText(kind)),
      ),
      el("span", "confirm-name", [service.name, src.self ? src.deviceLabel : src.text].filter(Boolean).join(" · ")),
    ));

    const remarkInput = el("input");
    Object.assign(remarkInput, {
      name: "remark",
      value: remarkVal,
      maxLength: 64,
      placeholder: service.name,
      spellcheck: false,
    });
    remarkInput.addEventListener("input", () => { remarkVal = remarkInput.value; });
    body.append(el("label", "", t("remark"), remarkInput));

    const forwardPreviewEl = el("div", "flow-strip");
    const forwardDotEl = el("span", "state-dot good");
    const syncForwardStatus = () => {
      const p = Number(localPortVal.trim());
      if (Number.isInteger(p) && p >= 1 && p <= 65535) {
        const tIp = targetIpVal.trim() || service.rules.ips[0]?.start || "";
        const tPort = targetPortVal.trim() || String(service.rules.ports[0]?.start ?? "");
        forwardPreviewEl.replaceChildren(
          el("span", "flow-node", `127.0.0.1:${p}`),
          el("span", "flow-arrow", "→"),
          el("span", "flow-node", `${tIp}:${tPort}`),
        );
        forwardPreviewEl.hidden = false;
        forwardDotEl.hidden = false;
      } else {
        forwardPreviewEl.hidden = true;
        forwardDotEl.hidden = true;
      }
    };
    syncForwardStatus();

    const turnOffHeadBtn = !pending && single && firstFwd ? button(t("access_turn_off"), () => {
      if (state.busy) return;
      clearPortErr();
      void switchForwardPort(firstFwd.service, firstFwd.target_ip, firstFwd.target_port, 0).then(() => {
        if (isCurrent()) {
          customize(service, labelFor(service.id, state.status), routing);
        }
      });
    }, "button sm ghost text-danger") : null;
    if (turnOffHeadBtn) turnOffHeadBtn.disabled = state.busy;

    const forwardChildren: HTMLElement[] = [
      el(
        "div",
        "access-card-head",
        el("span", "inline-tags", el("span", "access-card-title", t("access_forward_title")), forwardDotEl),
        ...(turnOffHeadBtn ? [turnOffHeadBtn] : []),
      ),
    ];

    const listed = single ? existingFwds.filter((f) => f !== firstFwd) : existingFwds;
    if (!pending && listed.length > 0) {
      const chipList = el("div", "fwd-chip-list", ...listed.map((f) => {
        const rm = createIconButton({
          icon: "close",
          title: t("local_port_clear"),
          label: `${t("local_port_clear")} 127.0.0.1:${f.local_port}`,
          variant: "ghost",
          size: "sm",
          onClick: () => {
            if (state.busy) return;
            void switchForwardPort(f.service, f.target_ip, f.target_port, 0).then(() => {
              if (isCurrent()) {
                customize(service, labelFor(service.id, state.status), routing);
              }
            });
          },
        });
        rm.disabled = state.busy;
        return el(
          "div",
          "fwd-chip",
          el("span", "mono", `127.0.0.1:${f.local_port} → ${f.target_ip}:${f.target_port}`),
          rm,
        );
      }));
      forwardChildren.push(chipList);
    }

    if (!pending && !single) {
      const targetIpInput = el("input");
      Object.assign(targetIpInput, { name: "target_ip", value: targetIpVal, maxLength: 15, spellcheck: false });
      const targetPortInput = el("input");
      Object.assign(targetPortInput, { name: "target_port", value: targetPortVal, type: "number", min: "1", max: "65535" });
      const onTargetChange = () => {
        targetIpVal = targetIpInput.value;
        targetPortVal = targetPortInput.value;
        const match = forwardFor(service.id, targetIpVal.trim(), Number(targetPortVal), state.status);
        if (match || existingFwds.some((f) => f.local_port === Number(localPortVal))) {
          localPortVal = match ? String(match.local_port) : "";
          localPortInput.value = localPortVal;
        }
        clearPortErr();
        syncForwardStatus();
      };
      targetIpInput.addEventListener("input", onTargetChange);
      targetPortInput.addEventListener("input", onTargetChange);
      forwardChildren.push(el(
        "div",
        "field-pair",
        el("label", "", t("local_target_ip"), targetIpInput),
        el("label", "", t("local_target_port"), targetPortInput),
      ));
    }

    const localPortInput = el("input");
    Object.assign(localPortInput, {
      name: "local_port",
      value: localPortVal,
      type: "number",
      min: "1",
      max: "65535",
      placeholder: t("local_port_placeholder"),
    });
    localPortInput.addEventListener("input", () => {
      localPortVal = localPortInput.value;
      clearPortErr();
      syncForwardStatus();
    });
    const suggestBtn = button(t("local_port_suggest"), () => {
      if (state.busy) return;
      const p = Number(localPortVal) || Number(targetPortVal) || undefined;
      void suggestFree(p);
    }, "button");
    suggestBtn.disabled = state.busy;
    const portField = el("div", "input-affix", el("span", "input-prefix mono", "127.0.0.1:"), localPortInput);
    const portRow = el("div", "host-ip-row", portField, suggestBtn);
    forwardChildren.push(portRow, forwardPreviewEl);
    body.append(el("div", focusPort && !routing ? "access-card is-priority" : "access-card", ...forwardChildren));

    if (routing) {
      const aliasPreviewEl = el("div", "flow-strip");
      const aliasDotEl = el("span", "state-dot good");
      const syncAliasStatus = () => {
        const preview = normalizeAliasPreview(aliasVal);
        const target = fixedIp ?? (aliasIpVal.trim() || service.rules.ips[0]?.start || "");
        if (preview) {
          aliasPreviewEl.replaceChildren(
            el("span", "flow-node", preview),
            ...(target ? [el("span", "flow-arrow", "→"), el("span", "flow-node", target)] : []),
          );
          aliasPreviewEl.hidden = false;
          aliasDotEl.hidden = false;
        } else {
          aliasPreviewEl.hidden = true;
          aliasDotEl.hidden = true;
        }
      };
      syncAliasStatus();

      const aliasInput = el("input");
      Object.assign(aliasInput, {
        name: "alias",
        value: aliasVal,
        placeholder: t("alias_placeholder"),
        maxLength: 72,
        spellcheck: false,
      });
      aliasInput.addEventListener("input", () => {
        const cleaned = aliasInput.value.replace(/\.fesen\.?$/i, "");
        if (cleaned !== aliasInput.value) aliasInput.value = cleaned;
        aliasVal = cleaned;
        syncAliasStatus();
      });
      const aliasField = el("div", "input-affix", aliasInput, el("span", "input-suffix mono", ".fesen"));

      const aliasChildren: HTMLElement[] = [
        el(
          "div",
          "access-card-head",
          el("span", "inline-tags", el("span", "access-card-title", t("access_alias_title")), aliasDotEl),
        ),
        aliasField,
        aliasPreviewEl,
      ];

      if (fixedIp === null) {
        const aliasIpInput = el("input");
        Object.assign(aliasIpInput, { name: "ip", value: aliasIpVal, maxLength: 15, spellcheck: false });
        aliasIpInput.addEventListener("input", () => {
          aliasIpVal = aliasIpInput.value;
          syncAliasStatus();
        });
        aliasChildren.push(el("label", "", t("alias_ip"), aliasIpInput));
      }

      body.append(el("div", "access-card", ...aliasChildren));
    }

    const errText = localError || (conflictPort ? t("local_port_occupied").replace("{port}", String(conflictPort)) : "");
    if (errText) {
      const box = el("div", "feedback error inline-port-alert", el("span", "", errText));
      box.setAttribute("role", "alert");
      if (conflictPort && suggestedPort && suggestedPort !== conflictPort) {
        box.append(button(t("switch_to_port").replace("{port}", String(suggestedPort)), () => {
          localPortVal = String(suggestedPort);
          clearPortErr();
          void saveAll();
        }, "button primary"));
      }
      body.append(box);
    }

    const saveBtn = button(t("save"), () => void saveAll(), "button primary");
    saveBtn.disabled = state.busy;
    const cancelBtn = button(t("cancel"), () => { if (!state.busy) editor.close(); }, "button");
    cancelBtn.disabled = state.busy;
    const footer = el("div", "dialog-footer", cancelBtn, saveBtn);

    form = el("form", "", header, body, footer);
    form.addEventListener("submit", (e) => {
      e.preventDefault();
      void saveAll();
    });

    editor.tabIndex = -1;
    editor.replaceChildren(form);
    if (!editor.open) {
      editor.showModal();
      (focusPort ? localPortInput : remarkInput).focus();
    }
  }

  async function saveAll() {
    if (state.busy) return;
    ++suggestion;
    localError = "";
    const tIp = targetIpVal.trim();
    const tPort = Number(targetPortVal);
    const lPortText = localPortVal.trim();
    const lPort = lPortText === "" ? 0 : Number(lPortText);

    const matchingFwd = forwardFor(service.id, tIp, tPort, state.status);

    if ((focusPort || lPortText !== "") && (!Number.isInteger(lPort) || lPort < 1 || lPort > 65535)) {
      localError = t("local_port_invalid");
      draw();
      return;
    }
    if (lPort > 0 || matchingFwd) {
      if (
        !/^\d{1,3}(\.\d{1,3}){3}$/.test(tIp)
        || toIp(toInt(tIp)) !== tIp
        || !service.rules.ips.some((r) => toInt(r.start) <= toInt(tIp) && toInt(tIp) <= toInt(r.end))
        || !Number.isInteger(tPort)
        || !service.rules.ports.some((r) => r.start <= tPort && tPort <= r.end)
      ) {
        localError = t("invalid_target");
        draw();
        return;
      }
    }

    state.busy = true;
    draw();
    try {
      const needForwardChange = lPort !== (matchingFwd?.local_port ?? 0) || (lPort > 0 && !matchingFwd?.active);

      if (needForwardChange) {
        try {
          state.status = await request({
            op: "set_local_forward",
            service: service.id,
            target_ip: tIp,
            target_port: tPort,
            local_port: lPort,
          }, false);
        } catch (err) {
          if (err === "conflict" && lPort > 0) {
            conflictPort = lPort;
            try {
              const s = await request({ op: "suggest_local_port", preferred: lPort }, false);
              suggestedPort = s.suggested_port ?? null;
            } catch {}
            return;
          }
          localError = failure(typeof err === "string" ? err : "internal");
          return;
        }
      }

      const alias = routing ? aliasVal.trim() : (label?.alias ?? "");
      const ip = fixedIp ?? (routing ? aliasIpVal.trim() : (label?.ip ?? null));
      if (routing || remarkVal.trim() !== (label?.remark ?? "")) {
        state.status = await request({
          op: "customize",
          id: service.id,
          remark: remarkVal.trim(),
          alias,
          ip: alias ? ip : null,
        }, false);
      }

      const fwd = forwardFor(service.id, tIp, tPort, state.status);
      if (focusPort && !fwd?.active) {
        localError = t(fwd?.error === "conflict" ? "local_port_conflict" : "route_missing");
        return;
      }
      editor.close();
      render(true);
      if (pending) pending.onReady();
      else if (focusPort && fwd?.active) notify(`127.0.0.1:${fwd.local_port}`);
    } catch (err) {
      localError = failure(typeof err === "string" ? err : "internal");
    } finally {
      state.busy = false;
      if (isCurrent()) draw();
    }
  }

  draw();
  if (focusPort && !localPortVal) {
    void suggestFree(Number(targetPortVal) || undefined);
  }
}
