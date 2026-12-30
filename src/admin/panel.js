"use strict";

(() => {
  const el = id => document.getElementById(id);
  const set = (id, value) => { el(id).textContent = value; };
  const dialog = el("confirm");
  const number = new Intl.NumberFormat("en", { maximumFractionDigits: 1 });
  const samples = [];
  let token = "", active, timer, pending;

  function duration(seconds) {
    if (seconds < 60) return Math.floor(seconds) + "s";
    const days = Math.floor(seconds / 86400);
    const hours = Math.floor(seconds / 3600) % 24;
    const minutes = Math.floor(seconds / 60) % 60;
    if (days) return days + "d " + hours + "h " + minutes + "m";
    return (hours ? hours + "h " : "") + minutes + "m " + Math.floor(seconds % 60) + "s";
  }

  function plot({ requests, uptime_seconds, generation }) {
    const time = performance.now();
    const last = samples.at(-1);
    if (last && (last.requests > requests || last.uptime_seconds > uptime_seconds ||
                 last.generation !== generation || time - last.time > 30000)) {
      samples.length = 0;
    }
    samples.push({ requests, uptime_seconds, generation, time });
    if (samples.length > 37) samples.shift();

    const waiting = samples.length < 2;
    el("chart").toggleAttribute("hidden", waiting);
    el("waiting").hidden = !waiting;
    if (waiting) {
      set("rate", "—");
      set("duration", "");
      set("peak", "");
      return;
    }

    const rates = samples.slice(1).map((sample, i) =>
      1000 * (sample.requests - samples[i].requests) / Math.max(1, sample.time - samples[i].time));
    const peak = Math.max(...rates);
    const span = Math.max(1, time - samples[0].time);
    const points = rates.map((rate, i) => {
      const x = Math.round(600 * (samples[i + 1].time - samples[0].time) / span);
      const y = 118 - Math.round(114 * rate / Math.max(1, peak));
      return (i ? "" : "M0 " + y) + " L" + x + " " + y;
    }).join("");
    el("line").setAttribute("d", points);
    el("area").setAttribute("d", points + " L600 120 H0 Z");
    set("rate", number.format(rates.at(-1)) + " req/s");
    set("duration", "Last " + duration(span / 1000));
    set("peak", "Peak " + number.format(peak) + " req/s");
  }

  function render(data) {
    set("version", "v" + data.version.replace(/^v/, ""));
    for (const id of ["requests", "errors", "connections", "generation", "sites", "routes"]) {
      set(id, number.format(data[id]));
    }
    set("uptime", duration(data.uptime_seconds));
    set("rss", data.rss_bytes == null ? "Unavailable" : number.format(data.rss_bytes / 1048576) + " MiB");
    for (const id of ["pools", "listeners"]) {
      el("no-" + id).hidden = data[id].length > 0;
      el(id).replaceChildren(...data[id].map(item => {
        const li = document.createElement("li");
        if (id === "pools") {
          li.textContent = item.name;
          const health = document.createElement("span");
          health.textContent = item.healthy + " / " + item.total + " healthy";
          health.className = item.healthy === item.total ? "ok" : "warn";
          li.append(health);
        } else {
          li.textContent = item;
        }
        return li;
      }));
    }
    plot(data);
    el("state").classList.remove("warn");
    set("state", "Updated " + new Date().toLocaleTimeString());
    set("fault", "");
  }

  function busy(value) {
    for (const id of ["connect", "refresh", "reload", "purge"]) el(id).disabled = value;
    el("signin").setAttribute("aria-busy", String(value));
  }

  function signOut(message = "") {
    clearInterval(timer);
    active?.abort();
    active = pending = undefined;
    token = "";
    samples.length = 0;
    if (dialog.open) dialog.close();
    el("dashboard").hidden = el("logout").hidden = true;
    el("login").hidden = false;
    el("signin").reset();
    el("auto").checked = true;
    for (const id of ["version", "fault", "notice", "pools", "listeners", "rate", "duration", "peak"]) set(id, "");
    for (const value of el("dashboard").querySelectorAll("dd")) value.textContent = "";
    el("line").removeAttribute("d");
    el("area").removeAttribute("d");
    set("login-error", message);
    busy(false);
    el("token").focus();
  }

  async function api(path, method, signal) {
    const response = await fetch(path, {
      method, signal, cache: "no-store", credentials: "omit", redirect: "error",
      headers: { Authorization: "Bearer " + token }
    });
    if (response.status === 401 || response.status === 403) {
      throw new Error("Access denied. Check your admin token.", { cause: "denied" });
    }
    const result = await response.json();
    if (!response.ok || (method === "POST" && result.ok !== true)) {
      throw new Error(result.error || "Server returned HTTP " + response.status, { cause: "server" });
    }
    return result;
  }

  async function update(action) {
    if (!token || active) return;
    const connecting = el("dashboard").hidden;
    const request = new AbortController();
    active = request;
    busy(true);
    const timeout = setTimeout(() => request.abort(), action ? 45000 : 15000);
    let posting = Boolean(action);
    try {
      if (posting) {
        set("notice", "");
        el("notice").classList.remove("warn");
        await api(action.path, "POST", request.signal);
        if (active !== request) return;
        posting = false;
        set("notice", action.success);
      }
      const data = await api("/api/status", "GET", request.signal);
      if (active !== request) return;
      render(data);
      if (connecting) {
        el("login").hidden = true;
        el("dashboard").hidden = el("logout").hidden = false;
        el("overview").focus();
        timer = setInterval(() => {
          if (el("auto").checked && !dialog.open) update();
        }, 5000);
      }
    } catch (error) {
      if (active !== request) return;
      const message = error.cause === "server" || error.cause === "denied" ? error.message :
        "No valid response. Check the server connection.";
      if (connecting || error.cause === "denied") return signOut(message);
      if (posting) {
        // Keep the outcome visible across automatic refreshes.
        set("notice", "Action could not be confirmed. " + message);
        el("notice").classList.add("warn");
      } else {
        set("state", "Refresh failed · showing previous data");
        el("state").classList.add("warn");
        set("fault", message);
      }
    } finally {
      clearTimeout(timeout);
      if (active === request) {
        active = undefined;
        busy(false);
      }
    }
  }

  el("signin").addEventListener("submit", event => {
    event.preventDefault();
    if (active) return;
    set("login-error", "");
    token = el("token").value.trim();
    el("token").value = "";
    if (!/^[!-~]+$/.test(token)) return signOut("Enter a valid admin token.");
    update();
  });
  el("connect").disabled = false;
  el("logout").onclick = () => signOut();
  window.addEventListener("pagehide", () => signOut());
  el("refresh").onclick = () => update();
  el("auto").onchange = () => {
    samples.length = 0;
    if (el("auto").checked) update();
  };

  function confirmAction(id, path, consequence, success) {
    el(id).onclick = () => {
      if (!token || active) return;
      pending = { path, success };
      set("question", el(id).textContent + "?");
      set("consequence", consequence);
      set("apply", el(id).textContent);
      dialog.showModal();
    };
  }
  confirmAction("reload", "/api/reload",
    "Apply the configuration on disk to this running server.", "Configuration reloaded.");
  confirmAction("purge", "/api/cache/purge",
    "Remove cached responses. New requests may increase load on your upstream servers.", "Cache cleared.");
  el("cancel").onclick = () => dialog.close();
  el("apply").onclick = () => {
    if (!dialog.open || !pending) return;
    dialog.close();
    update(pending);
    pending = undefined;
  };
})();
