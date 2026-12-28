// The phone page. It pairs with the key in the URL fragment, or the one it
// kept from last time, then shows the fleet and lets a person answer blocked
// agents. Everything it puts on screen is text it decrypted itself, set with
// textContent: nothing from the network is ever inserted as markup. The key
// lives in localStorage and nowhere else on the phone; the fragment is dropped
// from the address bar as soon as it is read.

const STORAGE_KEY = "orbix-relay-key";
const STORAGE_DEVICE = "orbix-relay-device";
const COMMAND_TIMEOUT_MS = 45000;

const client = createClient();
let fleet = null;
let stream = null;
let streamBackoff = 1000;
let pending = new Map();
let busy = new Set();
// Refreshes and commands each await a numbered reply: one at a time, so each
// reply is the next one expected whatever order they were asked in.
const inReplyOrder = oneAtATime();

const element = (tag, className, text) => {
  const node = document.createElement(tag);
  if (className) node.className = className;
  if (text !== undefined) node.textContent = text;
  return node;
};

function setStatus(text, cls) {
  document.getElementById("status").textContent = text;
  document.getElementById("dot").className = `dot ${cls || ""}`;
}

let toastTimer = null;
function toast(text, isError) {
  const node = document.getElementById("toast");
  node.textContent = text;
  node.className = `toast show${isError ? " error" : ""}`;
  clearTimeout(toastTimer);
  toastTimer = setTimeout(() => {
    node.className = "toast";
  }, isError ? 6000 : 2500);
}

function notice(text, isError, detail) {
  const main = document.getElementById("main");
  main.replaceChildren(element("div", `notice${isError ? " error" : ""}`, text));
  if (detail) main.firstChild.append(element("pre", "", detail));
  setStatus(isError ? "blocked" : "not paired", isError ? "off" : "");
}

function phoneLabel() {
  const platform = (navigator.userAgentData && navigator.userAgentData.platform) || navigator.platform || "";
  return `phone · ${platform}`.slice(0, 64);
}

function agentKey(agent, machine) {
  return `${machine.id}/${agent.pane_id}`;
}

function formatAge(sinceMs) {
  if (!sinceMs) return "";
  const seconds = Math.max(0, Math.round((Date.now() - sinceMs) / 1000));
  if (seconds < 60) return `${seconds}s`;
  const minutes = Math.floor(seconds / 60);
  if (minutes < 60) return `${minutes}m`;
  const hours = Math.floor(minutes / 60);
  return hours < 24 ? `${hours}h${String(minutes % 60).padStart(2, "0")}m` : `${Math.floor(hours / 24)}d`;
}

function errorText(error) {
  if (!error) return "failed";
  const code = error.code || "";
  const message = error.message || "";
  if (code === "agent_not_blocked") return "that agent is no longer blocked";
  if (code === "approval_dialog_changed") return "the dialog changed since you read it; check the new one";
  if (code === "machine_offline" || code === "command_timeout") return message;
  return message ? `${message}${code ? ` (${code})` : ""}` : code;
}

const command = (action, machine) => inReplyOrder(() => commandNow(action, machine));

async function commandNow(action, machine) {
  const id = `c-${b64(randomBytes(9))}`;
  const envelope = await client.seal(JSON.stringify({ type: "command", id, machine, action }));
  const response = await fetch("/api/command", {
    method: "POST",
    headers: client.headers(),
    body: JSON.stringify(envelope),
    cache: "no-store",
  });
  const body = await response.json().catch(() => ({}));
  if (!response.ok) {
    const error = new Error(body.message || `the relay answered ${response.status}`);
    error.code = body.error || "http";
    throw error;
  }
  const message = await client.openReply(body);
  if (message.type === "result") return message;
  // Accepted for a linked machine: the result arrives on the stream.
  return new Promise((resolve, reject) => {
    const timer = setTimeout(() => {
      pending.delete(id);
      reject(new Error("the machine did not answer in time"));
    }, COMMAND_TIMEOUT_MS);
    pending.set(id, { resolve, reject, timer });
  });
}

async function answer(agent, machine, action, buttons) {
  const key = agentKey(agent, machine);
  if (busy.has(key)) return;
  busy.add(key);
  for (const button of buttons) button.disabled = true;
  try {
    const result = await command(action, machine.id);
    if (result.ok) toast(answerText(action, agent));
    else toast(errorText(result.error), true);
  } catch (error) {
    toast(errorText(error), true);
  } finally {
    busy.delete(key);
    if (fleet) render();
  }
}

function answerText(action, agent) {
  if (action.type === "agent.interrupt") return `interrupted ${agent.name || agent.pane_id}`;
  if (action.option) {
    const option = (agent.blocked && agent.blocked.options.find((o) => o.id === action.option)) || {};
    return `${option.label || action.option} · ${agent.name || agent.pane_id}`;
  }
  return `${action.answer === "yes" ? "approved" : "declined"} ${agent.name || agent.pane_id}`;
}

function blockedCard(agent, machine) {
  const blocked = agent.blocked || {};
  const card = element("div", "card blocked");
  card.dataset.agent = agentKey(agent, machine);
  const title = element("h3", "", agent.name || agent.pane_id);
  const sub = element("div", "sub");
  sub.append(
    element("b", "", `${agent.kind || "agent"} · ${machine.name}`),
    document.createTextNode(` · ${agent.workspace_id}${blocked.class ? ` · ${blocked.class}` : ""}${blocked.since_ms ? ` · blocked ${formatAge(blocked.since_ms)}` : ""}`),
  );
  if (blocked.reason) {
    sub.append(document.createTextNode(` · ${blocked.reason}${blocked.reset_at ? ` until ${blocked.reset_at}` : ""}`));
  }
  card.append(title, sub);
  if (blocked.excerpt) card.append(element("pre", "excerpt", blocked.excerpt));
  const actions = element("div", "actions");
  const buttons = [];
  if (blocked.options && blocked.options.length) {
    actions.classList.add("three");
    for (const option of blocked.options) {
      const button = element("button", "", option.label || option.id);
      button.addEventListener("click", () =>
        answer(agent, machine, { type: "approvals.answer", target: agent.pane_id, option: option.id }, buttons),
      );
      buttons.push(button);
      actions.append(button);
    }
  } else if (blocked.answer_keys) {
    const approve = element("button", "approve", "Approve");
    const decline = element("button", "decline", "Decline");
    const classParam = blocked.class ? { class: blocked.class } : {};
    const base = { type: "approvals.answer", target: agent.pane_id, ...classParam };
    approve.addEventListener("click", () => answer(agent, machine, { ...base, answer: "yes" }, buttons));
    decline.addEventListener("click", () => answer(agent, machine, { ...base, answer: "no" }, buttons));
    if (blocked.answer_keys.yes.length === 0) approve.disabled = true;
    if (blocked.answer_keys.no.length === 0) decline.disabled = true;
    buttons.push(approve, decline);
    actions.append(approve, decline);
  } else {
    actions.append(element("div", "sub", "This dialog has no known answer keys; answer it from a terminal."));
  }
  const interrupt = element("button", "ghost wide", "Interrupt");
  interrupt.addEventListener("click", () =>
    answer(agent, machine, { type: "agent.interrupt", target: agent.pane_id }, buttons),
  );
  buttons.push(interrupt);
  actions.append(interrupt);
  if (busy.has(agentKey(agent, machine))) for (const button of buttons) button.disabled = true;
  card.append(actions);
  return card;
}

function statusPill(status) {
  return element("span", `pill ${status}`, status);
}

function machineDetails(machine) {
  const details = element("details", "card machine");
  const summary = element("summary");
  const counts = { blocked: 0, working: 0, idle: 0, done: 0, unknown: 0 };
  for (const agent of machine.agents) counts[agent.status] = (counts[agent.status] || 0) + 1;
  const active = (machine.runs || []).filter((run) => run.status === "running").length;
  summary.append(
    element("span", `dot ${machine.online ? "live" : "off"}`),
    element("span", "title", machine.name),
    element(
      "span",
      "counts",
      machine.online
        ? `${counts.blocked} blocked · ${counts.working} working · ${counts.idle + counts.done} idle${active ? ` · ${active} run${active > 1 ? "s" : ""}` : ""}`
        : "offline",
    ),
  );
  details.append(summary);
  if (machine.error) details.append(element("div", "empty", machine.error));
  if (machine.runs && machine.runs.length) details.append(runsBlock(machine.runs));
  const byWorkspace = new Map();
  for (const agent of machine.agents) {
    if (!byWorkspace.has(agent.workspace_id)) byWorkspace.set(agent.workspace_id, []);
    byWorkspace.get(agent.workspace_id).push(agent);
  }
  for (const workspace of machine.workspaces) {
    const agents = byWorkspace.get(workspace.id) || [];
    byWorkspace.delete(workspace.id);
    details.append(workspaceBlock(workspace.label, agents));
  }
  for (const [id, agents] of byWorkspace) details.append(workspaceBlock(id, agents));
  if (!machine.agents.length) details.append(element("div", "empty", "no agents"));
  return details;
}

const RUN_STATUS = {
  running: "working",
  done: "done",
  timed_out: "unknown",
  stopped: "unknown",
  budget_exceeded: "blocked",
  failed: "blocked",
};

// Active runs first, then the most recent finished ones.
function runsBlock(runs) {
  const block = element("div", "ws");
  block.append(element("div", "label", "Runs"));
  const ordered = [...runs].sort((left, right) => {
    const rank = (run) => (run.status === "running" ? 0 : 1);
    return rank(left) - rank(right) || right.started_at - left.started_at;
  });
  for (const run of ordered) {
    const row = element("div", "row");
    const name = element("div", "name", run.run_id);
    const meta = element("span", "meta", `${run.worker_count} worker${run.worker_count === 1 ? "" : "s"} · ${run.started_at ? formatAge(run.started_at) : ""}`);
    name.append(document.createTextNode(run.team ? `  ${run.team}` : ""));
    row.append(statusPill(RUN_STATUS[run.status] || "unknown"), name, meta);
    block.append(row);
  }
  return block;
}

function workspaceBlock(label, agents) {
  const block = element("div", "ws");
  block.append(element("div", "label", label));
  for (const agent of agents) {
    const row = element("div", "row");
    const name = element("div", "name", agent.name || agent.pane_id);
    const meta = element("span", "meta", [agent.kind, agent.model].filter(Boolean).join(" · ") || agent.pane_id);
    name.append(document.createTextNode(`  ${agent.pane_id}`));
    row.append(statusPill(agent.status), name, meta);
    block.append(row);
  }
  return block;
}

function render() {
  if (!fleet) return;
  const main = document.getElementById("main");
  const blocked = [];
  const machines = [];
  for (const machine of fleet.machines) {
    machines.push(machine);
    for (const agent of machine.agents) if (agent.status === "blocked") blocked.push([agent, machine]);
  }
  const online = machines.filter((m) => m.online).length;
  setStatus(`${blocked.length ? `${blocked.length} blocked · ` : ""}${online}/${machines.length} machines`, "live");
  const nodes = [];
  if (withoutWebCrypto) {
    nodes.push(
      element(
        "div",
        "notice",
        "Opened over plain HTTP: decrypting with the page's own cryptography, the same wire format, a little slower. HTTPS is still recommended; see the relay page.",
      ),
    );
  }
  if (blocked.length) {
    nodes.push(element("h2", "", "Needs an answer"));
    for (const [agent, machine] of blocked) nodes.push(blockedCard(agent, machine));
  }
  nodes.push(element("h2", "", "Fleet"));
  if (!machines.length) nodes.push(element("div", "empty", "no machines yet"));
  for (const machine of machines) {
    const details = machineDetails(machine);
    // Keep open what the person opened; open a machine with blocked agents.
    const before = main.querySelector(`details[data-machine="${machine.id}"]`);
    details.dataset.machine = machine.id;
    details.open = before ? before.open : machine.agents.some((a) => a.status === "blocked");
    nodes.push(details);
  }
  const footer = element("footer");
  footer.append(element("div", "", `paired as ${localStorage.getItem(STORAGE_DEVICE) || "this phone"} · the key stays on this phone`));
  const unpair = element("button", "ghost", "Unpair this phone");
  unpair.addEventListener("click", () => {
    localStorage.removeItem(STORAGE_KEY);
    localStorage.removeItem(STORAGE_DEVICE);
    location.reload();
  });
  footer.append(unpair);
  nodes.push(footer);
  main.replaceChildren(...nodes);
}

const refresh = () => inReplyOrder(refreshNow);

async function refreshNow() {
  const response = await fetch("/api/state", { headers: client.headers(), cache: "no-store" });
  if (!response.ok) throw new Error(`the relay answered ${response.status}`);
  const message = await client.openReply(await response.json());
  if (message.type !== "state") throw new Error("expected the fleet state");
  fleet = message.fleet;
  render();
}

async function handleStreamMessage(message) {
  if (message.type === "state") {
    fleet = message.fleet;
    render();
  } else if (message.type === "result") {
    const entry = pending.get(message.id);
    if (!entry) return;
    pending.delete(message.id);
    clearTimeout(entry.timer);
    entry.resolve(message);
  }
}

async function readStream(signal) {
  const response = await fetch("/api/events", { headers: client.headers(), cache: "no-store", signal });
  if (!response.ok || !response.body) throw new Error(`the relay answered ${response.status}`);
  const reader = response.body.getReader();
  const decoder = new TextDecoder();
  let buffer = "";
  for (;;) {
    const { value, done } = await reader.read();
    if (done) return;
    buffer += decoder.decode(value, { stream: true });
    let cut;
    while ((cut = buffer.indexOf("\n\n")) >= 0) {
      const frame = buffer.slice(0, cut);
      buffer = buffer.slice(cut + 2);
      for (const line of frame.split("\n")) {
        if (!line.startsWith("data:")) continue;
        const message = await client.openStream(JSON.parse(line.slice(5).trim()));
        await handleStreamMessage(message);
      }
    }
  }
}

async function keepStream() {
  let controller = new AbortController();
  stream = controller;
  for (;;) {
    try {
      await readStream(controller.signal);
      throw new Error("the relay closed the stream");
    } catch (error) {
      if (controller.signal.aborted || (error && error.name === "AbortError")) return;
      setStatus("reconnecting…", "connecting");
      // A gap in the stream is a gap in the sequence: pair again, so the
      // counters start over, rather than skip what was missed.
      await new Promise((resolve) => setTimeout(resolve, streamBackoff));
      streamBackoff = Math.min(streamBackoff * 2, 30000);
      try {
        await start(false);
      } catch (restartError) {
        if (restartError && restartError.status === 401) {
          notice("This phone's key no longer opens the relay: it was revoked. Pair again with a new link from `orbix relay pair`.", true);
          return;
        }
      }
      controller = new AbortController();
      stream = controller;
    }
  }
}

// Shown once the page knows it is decrypting without WebCrypto.
let withoutWebCrypto = false;

async function start(first) {
  if (!webCryptoAvailable()) {
    const fallback = globalThis.orbixRelayFallback;
    if (!fallback || !fallback.available) {
      notice("This browser offers no cryptography the page can use: it has neither WebCrypto (which browsers provide only on https:// or http://localhost) nor BigInt. Update the browser, or open the relay over https.", true);
      return;
    }
    withoutWebCrypto = true;
  }
  const fromFragment = pairingKeyFromFragment(location.hash);
  let key = fromFragment;
  if (!key) {
    const saved = localStorage.getItem(STORAGE_KEY);
    if (saved) key = unb64(saved);
  }
  if (!key || key.length !== 32) {
    notice(
      "Not paired yet. On the relay machine run `orbix relay pair` and open the link it prints (or scan its QR code) on this phone. The key travels in the link's #fragment, which never reaches the relay or the network.",
    );
    return;
  }
  // The key never leaves the phone: drop it from the address bar once read.
  if (fromFragment) history.replaceState(null, "", location.pathname + location.search);
  setStatus("pairing…", "connecting");
  let paired;
  try {
    paired = await client.pair("", key, "phone", phoneLabel());
  } catch (error) {
    if (error && error.status === 401) {
      localStorage.removeItem(STORAGE_KEY);
      localStorage.removeItem(STORAGE_DEVICE);
      notice("That pairing link was used or expired" + (fromFragment ? "." : ", or this phone's key was revoked.") + " Pair again with a new link from `orbix relay pair`.", true);
      return;
    }
    throw error;
  }
  // A first pairing hands back a fresh key of this phone's own.
  localStorage.setItem(STORAGE_KEY, b64(paired.rotated || key));
  localStorage.setItem(STORAGE_DEVICE, paired.device || "");
  streamBackoff = 1000;
  await refresh();
  if (first) keepStream();
}

document.addEventListener("visibilitychange", () => {
  if (document.visibilityState !== "visible" || !client.paired) return;
  refresh().catch(() => {});
});

start(true).catch((error) => {
  notice("Could not reach the relay.", true, errorText(error));
});
