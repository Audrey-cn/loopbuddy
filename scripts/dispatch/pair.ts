// Run the unmodified CLI under an isolated HOME against a local HTTP fixture.
import { BridgeStore, createDispatchServer, DEFAULT_SANITIZER_FLAGS, parseSmartImportText } from "./packages/core/src/index.ts";
import { createServer } from "node:http";
import { once } from "node:events";
import { mkdirSync, writeFileSync } from "node:fs";
import { spawn } from "node:child_process";
import { setTimeout as delay } from "node:timers/promises";
import { join } from "node:path";
import assert from "node:assert/strict";

const home = process.env.HOME!;
assert(home === process.env.TMPDIR && !process.env.OPENAI_API_KEY);
const work = join(home, "loop-fixture");
mkdirSync(work);
const key = "fixture-loopbuddy-local";
const expectedLocal = Number(process.argv[3] ?? 0);
assert(expectedLocal === 0 || expectedLocal === 1);
for (const [url, expected] of [["http://127.0.0.1:18766/v1", expectedLocal], ["https://example.com/v1", 1]] as const) {
  const paste = JSON.stringify({ name: "Sample", baseUrl: url, apiKey: key, model: "sample" });
  const count = parseSmartImportText(paste, []).length;
  assert.equal(count, expected, "smart-import candidate count");
  console.log("Parsed candidates for", url, count);
}

const host = "127.0.0.1";
let mode = "text", hits = 0, lastPayload: any;
const mock = createServer(async (req, res) => {
  req.setEncoding("utf8");
  let raw = "";
  for await (const chunk of req) {
    raw += chunk;
  }
  const payload = lastPayload = JSON.parse(raw);
  assert.equal(payload.model, "sample");
  assert(req.url === "/v1/chat/completions" && payload.messages.length);
  assert.equal(payload.stream, true);
  assert.equal(req.headers.authorization, undefined);
  hits++;
  res.writeHead(200, { "Content-Type": "text/event-stream" });
  const data = (item: unknown) => res.write("data: " + JSON.stringify(item) + "\n\n");
  const base = { id: "chatcmpl-test", created: 1770000000, model: "sample", object: "chat.completion.chunk" };
  const call = {
    index: 0, id: "call_mock", type: "function",
    function: { name: "weather", arguments: JSON.stringify({ city: "上海" }) },
  };
  const delta = mode === "tool"
    ? { role: "assistant", tool_calls: [call] }
    : { role: "assistant", content: "你好🌙" };
  data({ ...base, choices: [{ index: 0, delta, finish_reason: null }] });
  data({ ...base, choices: [{ index: 0, delta: {}, finish_reason: mode === "tool" ? "tool_calls" : "stop" }],
    usage: { prompt_tokens: 12, completion_tokens: 4, total_tokens: 16 } });
  res.end("data: [DONE]\n\n");
});

mock.listen(0, host);
await once(mock, "listening");
const reserve = createServer();
reserve.listen(0, host);
await once(reserve, "listening");
const port = (reserve.address() as any).port;
reserve.close();
await once(reserve, "close");
const url = "http://127.0.0.1:" + port;
writeFileSync(join(work, "config.json"), JSON.stringify({ port, api_key: key, variant: "cn" }));
const child = spawn(process.argv[2]!, ["serve", "--local-model-port", String((mock.address() as any).port)], { stdio: "ignore", env: { HOME: home, PATH: process.env.PATH,
    LOOPBUDDY_CONFIG_DIR: work, WORKBUDDY_AUTH_FILE: join(home, "absent.cn"), WORKBUDDY_AI_AUTH_FILE: join(home, "absent.global") } });
process.once("exit", () => {
  if (child.exitCode === null && child.signalCode === null) child.kill("SIGKILL");
});

const dataDir = join(home, "mock-dispatch");
const gateway = createDispatchServer({ dataDir, port: 0, watch: false, configPath: join(home, "config.json"),
  ccSwitchLiveStatePath: join(home, "fake.json"), ccSwitchDbPath: join(home, "mock.db"), sandbox: true, maxTransientRetries: 0 });
let passed = 0;
try {
  let ready = false;
  for (let i = 0; i < 100 && !ready; i++) {
    assert.equal(child.exitCode, null, "fixture CLI exited during startup");
    ready = await fetch(url + "/health", { signal: AbortSignal.timeout(500) }).then(r => r.json()).then(v => v.service === "loopbuddy").catch(() => false);
    if (!ready)
      await delay(50);
  }
  assert(ready, "fixture did not start");
  gateway.store.setRoutes({ version: 1, defaultSlotId: "dispatch", slots: [{ slotId: "dispatch", displayName: "Dispatch",
        maxTokens: 100000, maxOutputTokens: 8000, supportsImages: false, targets: [{ upstreamId: "fixture", model: "sample" }] }] });
  gateway.store.setUpstreams({ version: 1, upstreams: [{ id: "fixture", name: "Sample", protocol: "openai", baseUrl: url + "/v1", apiKey: key,
        enabled: true, sanitizer: { ...DEFAULT_SANITIZER_FLAGS } }] });

  // Validate the persisted profile with a separate reader.
  const disk = new BridgeStore({ dataDir });
  try {
    const provider = disk.getUpstream("fixture");
    assert.equal(provider?.protocol, "openai");
    assert.equal(provider?.baseUrl, url + "/v1");
    assert.equal(provider?.enabled, true);
    assert(provider?.apiKey === key);
    const routes = disk.getRoutes();
    assert.equal(routes.defaultSlotId, "dispatch");
    const target = routes.slots.find(s => s.slotId === "dispatch")?.targets[0];
    assert.equal(target?.upstreamId, "fixture");
    assert.equal(target?.model, "sample");
    console.log("PASS explicit provider and route persistence");
  }
  finally {
    disk.close();
  }

  await gateway.start();
  const endpoint = "http://127.0.0.1:" + gateway.port;
  const dispatchHeaders = { "content-type": "application/json", "x-agy-bridge-token": gateway.bridgeToken,
    "anthropic-version": "2023-06-01" };
  let assistantCall;
  const headers = { "content-type": "application/json", authorization: "Bearer " + key };
  const messages = [{ role: "user", content: "合成测试" }];
  const post = (base: string, path: string, body: any, h: any) => fetch(base + "/v1/" + path, { method: "POST", headers: h, body: JSON.stringify(body), signal: AbortSignal.timeout(3000) });
  for (const path of ["messages", "responses"]) {
    const res = await post(url, path, path === "messages" ? { model: "sample", messages, max_tokens: 64 } : { model: "sample", input: "合成测试" }, headers);
    await res.text();
    assert.equal(res.status, 404);
    console.log("Direct LoopBuddy", path, res.status);
  }

  const schema = { type: "object", properties: { city: { type: "string" } }, required: ["city"] };
  const fn = { name: "weather", description: "test", parameters: schema };

  for (mode of ["text", "tool"]) {
    const res = await post(url, "chat/completions", {
      model: "sample", messages, stream: false,
      ...(mode === "tool" ? { tools: [{ type: "function", function: fn }] } : {}),
    }, headers);
    assert.equal(res.status, 200);
    const message = (await res.json()).choices[0].message;
    if (mode === "text")
      assert.equal(message.content, "你好🌙");
    else {
      const call = message.tool_calls[0];
      assert.equal(call.id, "call_mock");
      assert.equal(call.function.name, "weather");
      assert.equal(JSON.parse(call.function.arguments).city, "上海");
    }
    console.log("PASS direct Chat Completions", mode);
  }

  for (mode of ["text", "tool"])
    for (const path of ["chat/completions", "messages", "responses"])
      for (const stream of [false, true]) {
        const tool = path === "messages" ? { name: fn.name, description: fn.description, input_schema: schema } : path === "responses" ?
          { type: "function", ...fn } : { type: "function", function: fn };
        const body = { model: "dispatch", stream, ...(mode === "tool" ? { tools: [tool] } : {}),
          ...(path === "responses" ? { input: "合成测试" } : { messages, max_tokens: 64 }) };
        const prev = hits;
        const res = await post(endpoint, path, body, dispatchHeaders);
        const raw = await res.text();
        const frames = stream ? raw.split(/\r?\n/).filter(l => l.startsWith("data: ") && !l.includes("[DONE]")).map(l => JSON.parse(l.slice(6))) : [];
        const single = stream ? undefined : JSON.parse(raw);
        let answer, id, name, args, terminal;
        if (path === "chat/completions") {
          const replies = stream ? frames.flatMap(f => f.choices).map(c => c.delta) : [single.choices[0].message];
          answer = replies.map(m => m.content ?? "").join("");
          const calls = replies.flatMap(m => m.tool_calls ?? []);
          id = calls[0]?.id;
          name = calls[0]?.function.name;
          args = calls.map(c => c.function.arguments).join("");
          const reason = mode === "tool" ? "tool_calls" : "stop";
          terminal = stream ? raw.includes("data: [DONE]") && frames.some(f => f.choices?.[0]?.finish_reason === reason) : single.choices[0].finish_reason === reason;
        }
        else if (path === "messages") {
          const item = stream ? frames.find(f => f.content_block)?.content_block : single.content[0];
          answer = stream ? frames.map(f => f.delta?.text ?? "").join("") : item.text;
          id = item?.id;
          name = item?.name;
          args = stream ? frames.map(f => f.delta?.partial_json ?? "").join("") : JSON.stringify(item.input);
          const reason = mode === "tool" ? "tool_use" : "end_turn";
          terminal = stream ? frames.at(-1)?.type === "message_stop" && frames.some(f => f.delta?.stop_reason === reason) : single.stop_reason === reason;
        }
        else {
          const final = stream ? frames.find(f => f.type === "response.completed")?.response : single;
          const item = final?.output?.[0];
          answer = item?.content?.[0]?.text;
          id = item?.call_id;
          name = item?.name;
          args = item?.arguments;
          terminal = final?.status === "completed";
        }
        const infn = lastPayload?.tools?.[0]?.function;
        const correct = lastPayload.messages.some((m: any) => m.role === "user" && JSON.stringify(m.content).includes("合成测试")) &&
          (mode === "text" ? answer === "你好🌙" : id === "call_mock" && name === "weather" && JSON.parse(args).city === "上海" &&
            infn?.name === "weather" && infn.parameters?.properties?.city?.type === "string");
        const good = res.status === 200 && hits === prev + 1 && correct && terminal;
        console.log("via Dispatch", mode, path, stream ? "stream" : "sync", res.status, "payload", correct, "terminal/shape", terminal, "fixture_calls", hits - prev, good ? "PASS" : "FAIL");
        assert(good, [mode, path, stream].join(" "));
        if (mode === "tool" && path === "chat/completions" && !stream) {
          assistantCall = single.choices[0].message;
        }
        passed++;
      }

  assert.equal(passed, 12);
  // Continue the synthetic response with a static result. No tool is registered or executed.
  mode = "text";
  const before = hits;
  const result = { role: "tool", tool_call_id: assistantCall.tool_calls[0].id, content: "fixture-result-晴天" };
  const reply = await post(endpoint, "chat/completions", {
    model: "dispatch", stream: false, messages: [...messages, assistantCall, result],
    tools: [{ type: "function", function: fn }],
  }, dispatchHeaders);
  assert.equal(reply.status, 200);
  assert.equal((await reply.json()).choices[0].message.content, "你好🌙");
  assert.equal(hits, before + 1);
  const history = lastPayload.messages;
  const call = history.find((m: any) => m.role === "assistant")?.tool_calls?.[0];
  assert.equal(call?.id, "call_mock");
  assert.equal(call?.function.name, "weather");
  assert.equal(history.at(-1).role, "tool");
  assert.equal(history.at(-1).tool_call_id, call.id);
  assert(JSON.stringify(history.at(-1).content).includes(result.content));
  console.log("PASS 12 protocol cases + synthetic tool result round trip. No model or tool executed.");
}
finally {
  child.kill("SIGINT");
  mock.closeAllConnections();
  mock.close();
  const timeout = setTimeout(() => child.kill("SIGKILL"), 3000);
  try {
    if (child.exitCode === null && child.signalCode === null)
      await once(child, "exit");
  }
  finally {
    clearTimeout(timeout);
    await gateway.stop();
  }
}
