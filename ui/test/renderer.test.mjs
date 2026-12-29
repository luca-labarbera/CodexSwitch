import assert from "node:assert/strict";
import { existsSync, readFileSync } from "node:fs";
import http from "node:http";
import path from "node:path";
import test from "node:test";
import { fileURLToPath } from "node:url";

import { chromium } from "playwright";

const appRoot = path.resolve(path.dirname(fileURLToPath(import.meta.url)), "..");
const dist = path.join(appRoot, "dist");

const bridgeSource = String.raw`
(() => {
  const calls = [];
  const subagents = { mode: "all", enabled: [], disabled: [], efforts: {}, proofs: {} };
  const selectedModel = {
    slug: "deepseek/deepseek-chat",
    displayName: "DeepSeek Chat",
    description: "Selected route used by the renderer fixture.",
    provider: "deepseek",
    enabled: true,
    visible: true,
    multiAgentVersion: "v1",
    subagentCertification: "v1",
    reasoningLevels: ["low", "medium", "high"],
    contextWindow: 128000,
    inputModalities: ["text"],
  };
  const oxProviders = [
    { id: "commandcode", displayName: "Command Code", kind: "api", configured: false },
    { id: "nousresearch", displayName: "Nous Research", kind: "api", configured: false },
    { id: "opencode-free", displayName: "OpenCode Free", kind: "anonymous", configured: true },
    { id: "opencode-go", displayName: "opencode Go/Zen", kind: "api", configured: true },
    { id: "openrouter", displayName: "OpenRouter", kind: "api", configured: false },
    { id: "venice", displayName: "Venice", kind: "api", configured: false },
  ];
  const knownOxModels = oxProviders.map((provider) => ({
    slug: provider.id + "/fixture-pro",
    displayName: "Fixture Pro (" + provider.displayName + ")",
    provider: provider.id,
    available: provider.id === "opencode-free" || provider.id === "opencode-go",
    contextWindow: 1048576,
    inputModalities: ["text", "image"],
    isFree: true,
  }));
  const activeOxModels = knownOxModels.filter((model) => model.available).map((model) => ({
    ...model,
    enabled: true,
    visible: false,
    multiAgentVersion: "v1",
    subagentCertification: "unknown",
  }));
  const target = {
    target: "codex",
    configured: true,
    active: true,
    enabledProviders: ["deepseek", "opencode-free", "opencode-go"],
    providers: [
      { id: "deepseek", displayName: "DeepSeek", kind: "api" },
      { id: "kilo-free", displayName: "Kilo Free", kind: "anonymous" },
      ...oxProviders.map(({ id, displayName, kind }) => ({ id, displayName, kind })),
    ],
    usageEvents: [{ at: new Date().toISOString(), model:"gpt-6-luna", provider:"openai", status:200, streamError:"context_limit" }],
    models: [selectedModel, ...activeOxModels],
    modelSettings: {
      subagents,
      picker: { hidden: [], visible: [selectedModel.slug], hasExplicitVisibility: true },
      localModels: {},
      visionBridge: { enabled: false },
    },
  };
  const snapshot = {
    targets: { codex: target },
    catalog: {
      source: "codex-router",
      configured: true,
      enabledProviders: ["deepseek", "opencode-free", "opencode-go"],
      models: [selectedModel, ...activeOxModels],
      knownModels: knownOxModels,
      picker: { hidden: [], visible: [selectedModel.slug], hasExplicitVisibility: true },
      subagents,
    },
    chatgptSession: { sharing: "disabled", session: "unavailable", present: false },
  };
  const providers = {
    providers: [
      {
        id: "deepseek",
        displayName: "DeepSeek",
        kind: "api",
        configured: true,
        action: "ready",
        credentialLabel: "DeepSeek API key",
        catalogSources: [{ id: "deepseek", displayName: "DeepSeek", kind: "models-endpoint" }],
      },
      {
        id: "kilo-free",
        displayName: "Kilo Free",
        kind: "anonymous",
        configured: true,
        action: "anonymous",
        credentialLabel: "No API key",
        catalogSources: [{ id: "kilo-free", displayName: "Kilo Free", kind: "models-endpoint" }],
      },
      ...oxProviders.map((provider) => ({
        ...provider,
        action: provider.configured ? "ready" : "provider-key",
        credentialLabel: provider.kind === "anonymous" ? "No API key" : provider.displayName + " API key",
      })),
    ],
  };

  const record = (name, ...args) => calls.push({ name, args });
  const catalog = (providerId) => {
    record("discoverProviderModels", providerId);
    if (providerId === "kilo-free") {
      return {
        provider: providerId,
        discovered: ["kilo-unselected-free"],
        registered: [],
        unregistered: ["kilo-unselected-free"],
        addable: ["kilo-unselected-free"],
        blocked: {},
        unavailable: [],
        free: ["kilo-unselected-free"],
      };
    }
    return {
      provider: providerId,
      discovered: ["catalog-addable", "blocked-preview"],
      registered: [],
      unregistered: ["catalog-addable", "blocked-preview"],
      addable: ["catalog-addable"],
      blocked: { "blocked-preview": "No certified protocol route is available." },
      unavailable: [],
      contextLengths: { "catalog-addable": 200000, "blocked-preview": 128000 },
      fetchedAt: "2026-08-24T00:00:00.000Z",
    };
  };

  let quotaRefreshed = false;
  const quotaResetAt = new Date(Date.now() + 60_000).toISOString();
  window.routerControl = Object.freeze({
    platform: navigator.platform.toLowerCase().includes("mac") ? "darwin" : "linux",
    getSnapshot: async () => snapshot,
    getChatGptSession: async () => ({ sharing: "disabled", session: "usable", present: true, email: "primary@example.com" }),
    getChatGptAccountPool: async () => ({
      version: 1,
      policy: {
        enabled: true,
        mode: "switch",
        strategy: "quota",
        autoSwitchThreshold: 0.1,
        sticky: true,
        stickyLimit: 50,
        maxCooldownSeconds: 300,
        priorityOrder: [],
        pausedAccountIds: [],
        selectedAccountId: "active",
      },
      accounts: {
        idle: { id: "idle", state: "active", paused: false, priority: 50, label: "Idle account", subscription: { status: "usable", authenticated: true, usable: true, expired: false, email: "idle@example.com" }, health: { state: "healthy" }, turns: 0, requests: 0, quota: { windows: [
          { limit: 100, remaining: 100, windowDurationMins: 300, resetAt: "2020-01-01T00:00:00Z" },
        ] } },
        named: { id: "named", state: "active", label: "ChatGPT account 6", subscription: { username: "demo-user" } },
        revoked: { id: "revoked", state: "revoked", paused: true, priority: 50, label: "Removed account", health: { state: "healthy" }, turns: 0, requests: 0 },
        active: { id: "active", state: "active", paused: false, priority: 50, label: "ChatGPT account 6", subscription: { username: "secondary-user", status: "usable", authenticated: true, usable: true, expired: false, email: "secondary@example.com" }, health: { state: "healthy" }, turns: 0, requests: 0, quota: { windows: [
          { name: "primary", limit: 100, remaining: 46, windowDurationMins: 10080 },
          { name: "secondary", limit: 100, remaining: quotaRefreshed ? 91 : 100, windowDurationMins: 300, resetAt: quotaResetAt },
        ] } },
        current: { id: "current", state: "active", paused: false, priority: 50, label: "Current account", subscription: { status: "usable", authenticated: true, usable: true, expired: false, email: "primary@example.com" }, health: { state: "healthy" }, turns: 0, requests: 0, quota: { windows: [
          { name: "primary", limit: 100, remaining: 77, windowDurationMins: 43200 },
          { name: "secondary", limit: 100, remaining: 46, windowDurationMins: 10080 },
        ] } },
        monthly: { id: "monthly", state: "active", paused: false, priority: 50, subscription: { status: "usable", authenticated: true, usable: true, expired: false, email: "monthly@example.com" }, health: { state: "healthy" }, turns: 0, requests: 0, quota: { windows: [
          { limit: 100, remaining: 77, windowDurationMins: 43200, resetAt: quotaResetAt },
        ] } },
        empty: { id: "empty", state: "active", paused: false, priority: 50, subscription: { status: "usable", authenticated: true, usable: true, expired: false, email: "empty@example.com" }, health: { state: "healthy" }, turns: 0, requests: 0 },
        exhausted: { id: "exhausted", state: "active", paused: false, priority: 50, subscription: { status: "usable", authenticated: true, usable: true, expired: false, email: "exhausted@example.com" }, health: { state: "healthy" }, turns: 0, requests: 0, quota: { windows: [
          { limit: 100, remaining: 90, windowDurationMins: 10080 },
          { limit: 100, remaining: 0, windowDurationMins: 300 },
        ] } },
      },
      sessions: { count: 0 },
      profile: { desired: "active", active: "active", pending: false, running: false },
    }),
    refreshChatGptAccountQuotas: async (force) => { record("refreshChatGptAccountQuotas", force); if (force) quotaRefreshed = true; return {}; },
    getProviders: async () => providers,
    getPresence: async () => ({ mode: "always" }),
    getHealth: async () => ({ ok: true, activity: { state: "idle", active: [], activeCount: 0 } }),
    controlTray: async () => ({ status: { supported: true } }),
    getAccountUsage: async () => ({}),
    getProviderUsage: async () => ({ providers: [] }),
    discoverProviderModels: async (providerId) => catalog(providerId),
    addProviderModels: async (providerId, modelIds) => {
      record("addProviderModels", providerId, [...modelIds]);
      return { ok: true };
    },
    setPickerModels: async (showAll) => {
      record("setPickerModels", showAll);
      return { ok: true };
    },
    setPickerModel: async () => ({ ok: true }),
    setProviderEnabled: async () => ({ ok: true }),
    setChatGptAccountSelection: async (selection) => {
      record("setChatGptAccountSelection", selection);
      return { ok: true };
    },
    setChatGptAccountPoolMode: async (mode) => {
      record("setChatGptAccountPoolMode", mode);
      return { ok: true };
    },
    setSubagentModel: async () => ({ ok: true }),
    setSubagentEffort: async () => ({ ok: true }),
    onOperation: () => () => {},
  });
  window.routerControlTest = Object.freeze({
    calls: () => calls.map((call) => ({ name: call.name, args: call.args })),
  });
})();
`;

function mimeType(filePath) {
  if (filePath.endsWith(".html")) return "text/html; charset=utf-8";
  if (filePath.endsWith(".js")) return "text/javascript; charset=utf-8";
  if (filePath.endsWith(".css")) return "text/css; charset=utf-8";
  if (filePath.endsWith(".svg")) return "image/svg+xml";
  if (filePath.endsWith(".png")) return "image/png";
  return "application/octet-stream";
}

function serveRenderer() {
  const server = http.createServer((request, response) => {
    const pathname = decodeURIComponent(new URL(request.url, "http://127.0.0.1").pathname);
    if (pathname === "/test-bridge.js") {
      response.writeHead(200, { "content-type": "text/javascript; charset=utf-8" });
      response.end(bridgeSource);
      return;
    }
    if (pathname === "/favicon.ico") {
      response.writeHead(204).end();
      return;
    }
    const relative = pathname === "/" ? "index.html" : pathname.replace(/^\/+/, "");
    const target = path.resolve(dist, relative);
    if (target !== dist && !target.startsWith(`${dist}${path.sep}`) || !existsSync(target)) {
      response.writeHead(404).end("not found");
      return;
    }
    let contents = readFileSync(target);
    if (relative === "index.html") {
      const html = contents.toString("utf8");
      assert.match(html, /<script defer/);
      contents = Buffer.from(
        html.replace('<script defer', '<script src="./test-bridge.js"></script><script defer'),
      );
    }
    response.writeHead(200, { "content-type": mimeType(target) });
    response.end(contents);
  });
  return new Promise((resolve) => {
    server.listen(0, "127.0.0.1", () => {
      const address = server.address();
      resolve({
        url: `http://127.0.0.1:${address.port}/`,
        close: () => new Promise((done) => {
          server.close(done);
          server.closeAllConnections?.();
        }),
      });
    });
  });
}

const chromiumPath = [
  process.env.CODEX_ROUTER_TEST_CHROMIUM,
  chromium.executablePath(),
  "/usr/bin/google-chrome",
  "/usr/bin/chromium",
  "/usr/bin/chromium-browser",
  "/Applications/Google Chrome.app/Contents/MacOS/Google Chrome",
  process.env.PROGRAMFILES && path.join(process.env.PROGRAMFILES, "Google", "Chrome", "Application", "chrome.exe"),
  process.env["PROGRAMFILES(X86)"] && path.join(process.env["PROGRAMFILES(X86)"], "Google", "Chrome", "Application", "chrome.exe"),
  process.env.LOCALAPPDATA && path.join(process.env.LOCALAPPDATA, "Google", "Chrome", "Application", "chrome.exe"),
].find((candidate) => candidate && existsSync(candidate));

test("the production renderer exposes model discovery and picker actions", { timeout: 60_000 }, async () => {
  assert.equal(existsSync(path.join(dist, "index.html")), true, "npm test must build the renderer first");
  assert.ok(chromiumPath, "No Chromium executable is available for the Control Center renderer test.");

  const { url, close } = await serveRenderer();
  const browser = await chromium.launch({
    executablePath: chromiumPath,
    headless: true,
    args: process.platform === "linux" ? ["--no-sandbox"] : [],
  });
  const pageErrors = [];
  try {
    const page = await browser.newPage({ viewport: { width: 1280, height: 840 } });
    await page.clock.install();
    page.on("pageerror", (error) => pageErrors.push(error.message));
    page.on("console", (message) => {
      if (message.type() === "error") pageErrors.push(message.text());
    });

    await page.goto(url, { waitUntil: "domcontentloaded" });
    await page.getByRole("navigation", { name: "Control center sections" }).waitFor();
    await page.getByRole("button", { name: "Status", exact: true }).click();
    await page.getByText("Context full", {exact:true}).first().waitFor({timeout:4000});
    await page.getByRole("button", { name: "Models", exact: true }).click();

    // The connections strip carries every account: connected providers as
    // chips, the rest behind one menu.
    const connections = page.locator(".pm-connections");
    await connections.waitFor();
    assert.match(await connections.innerText(), /3 of 8 connected/);
    assert.deepEqual(
      (await connections.locator(".pm-chip:not(.pm-chip-add)").allTextContents()).map((text) => text.trim()).sort(),
      ["DeepSeek", "OpenCode Free", "opencode Go/Zen"].sort(),
    );
    await connections.getByRole("button", { name: "Connect provider", exact: true }).click();
    const connectMenu = page.locator(".pm-connect-menu");
    await connectMenu.waitFor();
    // An anonymous endpoint is not connected until it is explicitly enabled,
    // so it belongs with the providers still waiting for a connection.
    assert.match(await connectMenu.innerText(), /Kilo Free/);
    assert.equal(await connectMenu.getByRole("menuitem").count(), 5);
    await page.keyboard.press("Escape");

    // A route that is only known to the registry still has to be findable, and
    // has to say which connection it is waiting for.
    const modelSearch = page.locator('input[placeholder="Search models"]');
    await modelSearch.fill("Fixture Pro");
    const oxFamily = page.locator(".pm-family-row").filter({ hasText: "Fixture Pro" });
    await oxFamily.waitFor();
    assert.match(await oxFamily.innerText(), /6 providers/);
    assert.doesNotMatch(await oxFamily.innerText(), /6 routes/i);
    await oxFamily.locator(".pm-family-open").click();
    assert.equal(await oxFamily.locator(".pm-route-row").count(), 6);
    assert.equal(await oxFamily.locator('.pm-route-row[data-availability="known"]').count(), 4);
    // Every row ends in the same slot: a switch you can use, or the button
    // that would make it usable.
    assert.equal(await oxFamily.getByRole("button", { name: /^Connect / }).count(), 4);
    const columns = await oxFamily.locator(".pm-route-head > span").allTextContents();
    assert.deepEqual(columns, ["Account", "Context", "Input", "In picker", "Subagents"]);
    await modelSearch.fill("");

    // Adding reads every connected provider's catalog at once. Only a provider
    // that is both connected and publishes a catalog is asked.
    await page.getByRole("button", { name: "Add models", exact: true }).click();
    const addDialog = page.locator(".pm-add-models");
    await addDialog.waitFor();
    await page.waitForFunction(() => window.routerControlTest.calls()
      .some((call) => call.name === "discoverProviderModels"));
    const bulkCatalogProviders = await page.evaluate(() => window.routerControlTest.calls()
      .filter((call) => call.name === "discoverProviderModels")
      .map((call) => call.args[0]));
    assert.deepEqual(bulkCatalogProviders, ["deepseek"]);

    const blockedRow = addDialog.locator(".pm-add-models-row").filter({ hasText: "blocked-preview" });
    await blockedRow.waitFor();
    assert.equal(await blockedRow.getAttribute("data-blocked"), "true");
    assert.equal(await blockedRow.locator("input[type=checkbox]").isDisabled(), true);
    assert.equal(await blockedRow.getByText("Not yet supported", { exact: true }).count(), 1);
    assert.equal(
      await blockedRow.locator(".pm-catalog-block-reason").innerText(),
      "No certified protocol route is available.",
    );

    const addableRow = addDialog.locator(".pm-add-models-row").filter({ hasText: "catalog-addable" });
    await addableRow.locator("input[type=checkbox]").check();
    await addDialog.getByRole("button", { name: "Add 1 model", exact: true }).click();
    await page.waitForFunction(() => window.routerControlTest.calls()
      .some((call) => call.name === "addProviderModels"));

    // Flipping a model must never move it. Sorting by the switch would throw
    // the row across the list at the moment the reader looks for confirmation.
    const modelNames = () => page.locator(".pm-family-main > strong").allTextContents();
    const orderBefore = await modelNames();
    assert.deepEqual(orderBefore, ["DeepSeek Chat", "Fixture Pro"]);
    const deepseekRow = page.locator(".pm-family-row").filter({ hasText: "DeepSeek Chat" });
    assert.equal((await deepseekRow.locator(".pm-family-state").innerText()).trim(), "On");
    await deepseekRow.locator('.pm-family-action input[type="checkbox"]').click();
    // Scope to the row's own state, not any "Off" inside its expanded panel.
    await deepseekRow.locator(".pm-family-state").filter({ hasText: "Off" }).waitFor();
    assert.deepEqual(await modelNames(), orderBefore);

    // Bulk switches live behind the overflow menu, off the main toolbar.
    await page.getByRole("button", { name: "More model actions", exact: true }).click();
    await page.getByRole("menuitem", { name: "Turn all on", exact: true }).click();
    await page.waitForFunction(() => window.routerControlTest.calls()
      .some((call) => call.name === "setPickerModels" && call.args[0] === true));

    const calls = await page.evaluate(() => window.routerControlTest.calls());
    assert.deepEqual(calls.find((call) => call.name === "addProviderModels")?.args, [
      "deepseek",
      ["catalog-addable"],
    ]);
    assert.equal(calls.some((call) => call.name === "setPickerModels" && call.args[0] === true), true);
    await page.getByRole("button", { name: "Settings", exact: true }).click();
    const accounts = page.locator(".subscription-account-row");
    const secondary = accounts.filter({ hasText: "secondary@example.com" });
    await secondary.waitFor();
    assert.doesNotMatch(await accounts.allInnerTexts().then(rows => rows.join(" ")), /ChatGPT account 6|secondary-user/);
    assert.match(await accounts.filter({hasText:"demo-user"}).innerText(), /Sign-in required/);
    assert.match(await accounts.filter({hasText:"primary@example.com"}).innerText(), /Current account/);
    assert.match(await secondary.innerText(), /100% 5h limit remaining/);
    assert.doesNotMatch(await secondary.innerText(), /46%/);
    const current = accounts.filter({ hasText: "primary@example.com" });
    const idle = accounts.filter({ hasText: "idle@example.com" });
    assert.match(await idle.innerText(), /100% 5h limit remaining · cached/);
    assert.doesNotMatch(await idle.innerText(), /renew|refreshing/);
    assert.match(await current.innerText(), /46% weekly limit remaining/);
    assert.doesNotMatch(await current.innerText(), /77%|5h/);
    assert.match(await accounts.filter({ hasText: "monthly@example.com" }).innerText(), /77% monthly limit remaining · renews/);
    assert.match(await accounts.filter({ hasText: "empty@example.com" }).innerText(), /Quota unavailable/);
    assert.match(await accounts.filter({ hasText: "exhausted@example.com" }).innerText(), /0% 5h limit remaining/);
    assert.equal(await page.evaluate(() => window.routerControlTest.calls()
      .filter((call) => call.name === "refreshChatGptAccountQuotas").length), 0,
      "opening the app and Settings must only read the saved quota");
    await page.getByRole("button", { name: "Refresh all data", exact: true }).click();
    await page.waitForFunction(() => document.querySelector('[aria-label="ChatGPT account to use"]')?.textContent.includes("91% 5h limit remaining"));
    const forcedBeforeReset = await page.evaluate(() => window.routerControlTest.calls()
      .filter((call) => call.name === "refreshChatGptAccountQuotas" && call.args[0] === true).length);
    assert.equal(forcedBeforeReset, 1, "the Refresh button must force a quota query");
    await page.clock.fastForward(61_000);
    assert.equal(await page.evaluate(() => window.routerControlTest.calls()
      .filter((call) => call.name === "refreshChatGptAccountQuotas").length), forcedBeforeReset,
      "the service owns reset scheduling; the renderer must not re-query other accounts");
    assert.deepEqual(pageErrors, [], `renderer errors: ${pageErrors.join("; ")}`);
  } finally {
    await browser.close();
    await close();
  }
});
