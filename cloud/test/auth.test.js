import assert from "node:assert/strict";
import { createHash, generateKeyPairSync, randomBytes, verify } from "node:crypto";
import { readFileSync } from "node:fs";
import test from "node:test";
import { Miniflare, convertV4MiniflareOptions } from "miniflare";

const config = JSON.parse(readFileSync("wrangler.jsonc", "utf8"));
const origin = "https://keeps.moderns.dev";
const random = () => randomBytes(32).toString("base64url");
const hash = value => createHash("sha256").update(value).digest("base64url");
const now = () => Math.floor(Date.now() / 1000);
const email = id => [id, "example.invalid"].join("@");
const directory = {
  families: [
    { id: "a", name: "One", members: ["first", "second", "both"].map(email) },
    { id: "b", name: "Two", members: ["third", "both"].map(email) },
  ],
  libraries: ["a", "a", "b"].map((familyID, i) => ({
    id: "cloud-" + i, name: "Library " + i, libraryID: "local",
    baseURL: "https://nas-" + i + ".invalid", familyID,
  })),
};

function fixture(t) {
  const { privateKey, publicKey } = generateKeyPairSync("ed25519");
  const clientId = random();
  const clientSecret = random();
  const grants = new Map();
  const options = dir => convertV4MiniflareOptions({
    name: config.name,
    compatibilityDate: config.compatibility_date,
    modules: true,
    scriptPath: config.main,
    cf: false,
    logRequests: false,
    unsafeInspectDurableObjects: true,
    durableObjects: { STORE: { className: "Store", useSQLite: true } },
    bindings: {
      GOOGLE_CLIENT_ID: clientId,
      GOOGLE_CLIENT_SECRET: clientSecret,
      SIGNING_KEY: JSON.stringify(privateKey.export({ format: "jwk" })),
      DIRECTORY: JSON.stringify(dir),
    },
    async outboundService(request) {
      assert.equal(request.url, "https://oauth2.googleapis.com/token");
      assert.equal(request.method, "POST");
      const form = new URLSearchParams(await request.text());
      assert.equal(form.get("grant_type"), "authorization_code");
      assert.ok(form.get("client_id") === clientId && form.get("client_secret") === clientSecret);
      assert.equal(form.get("redirect_uri"), origin + "/auth/callback");
      const grant = grants.get(form.get("code"));
      assert.ok(grant);
      grants.delete(form.get("code"));
      assert.ok(hash(form.get("code_verifier")) === grant.challenge);
      const payload = Buffer.from(JSON.stringify(grant.claims)).toString("base64url");
      return Response.json({ id_token: "header." + payload + ".signature" });
    },
  });
  const mf = new Miniflare(options(directory));
  t.after(() => mf.dispose());

  async function send(path, { token, cookie, body, method = "GET" } = {}) {
    const headers = {};
    if (token) headers.Authorization = "Bearer " + token;
    if (cookie) headers.Cookie = cookie;
    if (body) headers["Content-Type"] = "application/json";
    const response = await mf.dispatchFetch(origin + path, {
      method, headers, body: JSON.stringify(body), redirect: "manual",
    });
    assert.equal(response.headers.get("Cache-Control"), "no-store");
    if (response.status >= 400) {
      const { detail } = await response.clone().json();
      assert.equal(typeof detail.code, "string");
      assert.equal(typeof detail.message, "string");
    }
    return response;
  }

  async function start(id = "first", overrides = {}) {
    const verifier = random();
    const state = random();
    const response = await send("/auth/start?" + new URLSearchParams({
      state, code_challenge: hash(verifier),
    }));
    assert.equal(response.status, 302);
    const cookie = response.headers.get("Set-Cookie");
    assert.match(cookie, /^__Host-[^=]+=/);
    for (const flag of ["Path=/", "Secure", "HttpOnly", "SameSite=Lax"]) {
      assert.ok(cookie.split("; ").includes(flag));
    }
    assert.ok(!cookie.includes("Domain="));
    const url = new URL(response.headers.get("Location"));
    assert.equal(url.origin + url.pathname, "https://accounts.google.com/o/oauth2/v2/auth");
    const params = url.searchParams;
    assert.equal(params.get("scope"), "openid email");
    assert.equal(params.get("prompt"), "select_account");
    assert.equal(params.get("response_type"), "code");
    assert.equal(params.get("redirect_uri"), origin + "/auth/callback");
    assert.equal(params.get("client_id"), clientId);
    assert.equal(params.get("code_challenge_method"), "S256");
    assert.ok(params.get("nonce") && params.get("state") && params.get("state") !== state);
    assert.ok(params.get("code_challenge") !== hash(verifier));
    const code = random();
    grants.set(code, {
      challenge: params.get("code_challenge"),
      claims: {
        iss: "https://accounts.google.com", aud: clientId, exp: now() + 300,
        sub: id, email: email(id).toUpperCase(), email_verified: true,
        nonce: params.get("nonce"), ...overrides,
      },
    });
    return { state, verifier, cookie: cookie.split(";")[0], code, googleState: params.get("state") };
  }

  function callback(flow, params = { code: flow.code }) {
    return send("/auth/callback?" + new URLSearchParams({ state: flow.googleState, ...params }),
      { cookie: flow.cookie });
  }

  async function finish(flow, error, params) {
    const response = await callback(flow, params);
    assert.equal(response.status, 302);
    const url = new URL(response.headers.get("Location"));
    assert.equal(url.protocol + "//" + url.host, "keeps-auth://callback");
    assert.equal(url.searchParams.get("state"), flow.state);
    assert.equal(url.searchParams.get("error"), error ?? null);
    const code = url.searchParams.get("code");
    if (error) assert.equal(code, null);
    else assert.ok(code && Buffer.from(code, "base64url").length === 32);
    return code;
  }

  function exchange(code, codeVerifier) {
    return send("/auth/token", { method: "POST", body: { code, codeVerifier } });
  }

  async function login(id) {
    const flow = await start(id);
    const response = await exchange(await finish(flow), flow.verifier);
    assert.equal(response.status, 200);
    const { sessionToken, account } = await response.json();
    assert.equal(Buffer.from(sessionToken, "base64url").length, 32);
    assert.deepEqual(account, { id, email: email(id).toUpperCase() });
    return sessionToken;
  }

  return {
    send, start, callback, finish, exchange, login, publicKey,
    list: token => send("/v1/libraries", { token }),
    issue: (token, id) => send("/v1/libraries/" + id + "/token", { token, method: "POST" }),
    configure: dir => mf.setOptions(options(dir)),
    storage: () => mf.unsafeGetDurableObjectStorage(config.name, "Store", { name: "auth" }),
  };
}

test("login, directory, Ed25519 signature, exact claims and signout", async t => {
  const app = fixture(t);
  const token = await app.login("both");
  assert.deepEqual(await (await app.list(token)).json(), {
    account: { id: "both", email: email("both").toUpperCase() }, ...directory,
  });
  const before = now();
  const response = await app.issue(token, "cloud-2");
  assert.equal(response.status, 200);
  const { accessToken, expiresAt } = await response.json();
  const [header, payload, signature] = accessToken.split(".");
  assert.ok(verify(null, Buffer.from(header + "." + payload), app.publicKey, Buffer.from(signature, "base64url")));
  assert.deepEqual(JSON.parse(Buffer.from(header, "base64url")), { alg: "EdDSA", typ: "JWT" });
  const claims = JSON.parse(Buffer.from(payload, "base64url"));
  assert.ok(Number.isInteger(expiresAt) && before <= claims.iat && claims.iat <= now());
  assert.deepEqual(claims, { iss: origin, aud: "cloud-2", sub: "both", iat: expiresAt - 86400, exp: expiresAt });
  assert.equal((await app.send("/auth/signout", { token, method: "POST" })).status, 204);
  assert.equal((await app.list(token)).status, 401);
  assert.equal((await app.issue(token, "cloud-2")).status, 401);
  assert.equal((await app.list()).status, 401);
});

test("both group members can issue tokens, other groups stay hidden, removal applies immediately", async t => {
  const app = fixture(t);
  const first = await app.login("first");
  for (const token of [first, await app.login("second")]) {
    const visible = await (await app.list(token)).json();
    assert.deepEqual(visible.families, [directory.families[0]]);
    assert.deepEqual(visible.libraries, directory.libraries.slice(0, 2));
    assert.equal((await app.issue(token, "cloud-0")).status, 200);
    const denied = await app.issue(token, "cloud-2");
    const absent = await app.issue(token, "absent");
    assert.equal(denied.status, 404);
    assert.equal(absent.status, 404);
    assert.deepEqual(await denied.json(), await absent.json());
  }
  const third = await app.login("third");
  const visible = await (await app.list(third)).json();
  assert.deepEqual(visible.families, [directory.families[1]]);
  assert.deepEqual(visible.libraries, [directory.libraries[2]]);
  assert.equal((await app.issue(third, "cloud-0")).status, 404);
  const changed = structuredClone(directory);
  changed.families[0].members.shift();
  await app.configure(changed);
  assert.equal((await app.issue(first, "cloud-0")).status, 404);
  assert.deepEqual((await (await app.list(first)).json()).families, []);
});

test("Google state and app code are single-use, including concurrent and failed exchanges", async t => {
  const app = fixture(t);
  const flow = await app.start();
  const code = await app.finish(flow);
  assert.equal((await app.callback(flow)).status, 400);
  const exchanges = await Promise.all([app.exchange(code, flow.verifier), app.exchange(code, flow.verifier)]);
  assert.deepEqual(exchanges.map(r => r.status).sort(), [200, 400]);
  for (const verifier of [random(), "short", null]) {
    const next = await app.start();
    const grant = await app.finish(next);
    assert.equal((await app.exchange(grant, verifier)).status, 400);
    assert.equal((await app.exchange(grant, next.verifier)).status, 400);
  }
});

test("browser binding, provider errors, claims and membership gate login", async t => {
  const app = fixture(t);
  const flow = await app.start();
  const other = await app.start();
  await app.finish({ ...flow, cookie: other.cookie }, "login_failed");
  assert.equal((await app.callback(flow)).status, 400);
  await app.finish({ ...other, cookie: null }, "login_failed");
  await app.finish(await app.start(), "access_denied", { error: "access_denied" });
  for (const override of [{ nonce: random() }, { aud: random() }, { iss: "invalid" },
                          { email_verified: false }, { email_verified: "true" }, { exp: now() }, { sub: "" }]) {
    await app.finish(await app.start("first", override), "login_failed");
  }
  await app.finish(await app.start("outsider"), "not_authorized");
  const db = await app.storage();
  assert.deepEqual(await db.exec("SELECT kind FROM records"), []);
});

test("invalid app parameters and untrusted Google state return 400", async t => {
  const app = fixture(t);
  for (const [state, challenge] of [["", random()], ["x".repeat(257), random()], ["bad&", random()],
                                   ["ok", "a".repeat(42)], ["ok", random() + "="], ["ok", "+".repeat(43)]]) {
    const response = await app.send("/auth/start?" + new URLSearchParams({ state, code_challenge: challenge }));
    assert.equal(response.status, 400);
  }
  assert.equal((await app.send("/auth/callback?state=" + random())).status, 400);
});

test("malformed directory, duplicate IDs and orphaned libraries fail explicitly", async t => {
  const app = fixture(t);
  const { families, libraries } = directory;
  for (const invalid of [null, { families }, { families: [...families, families[0]], libraries },
    { families, libraries: [...libraries, libraries[0]] }, { families: [], libraries },
    { families, libraries: [{ ...libraries[0], baseURL: "invalid" }] }]) {
    await app.configure(invalid);
    const response = await app.list();
    assert.equal(response.status, 500);
    assert.equal((await response.json()).detail.code, "invalid_directory");
  }
});

test("SQLite stores digests, expires and cleans up grants, and slides active sessions", async t => {
  const app = fixture(t);
  const before = now();
  const abandoned = await app.start();
  const db = await app.storage();
  async function checkRecord(kind, token, ttl, since) {
    const rows = await db.exec("SELECT digest, value, expires FROM records WHERE kind = ?", kind);
    assert.equal(rows.length, 1);
    const [row] = rows;
    assert.ok(row.digest === hash(token) && !row.value.includes(token));
    assert.ok(row.expires >= since + ttl && row.expires <= now() + ttl);
  }
  await checkRecord("login", abandoned.googleState, 600, before);
  await db.exec("UPDATE records SET expires = 0 WHERE kind = 'login'");
  assert.equal((await app.callback(abandoned)).status, 400);
  const flow = await app.start();
  await checkRecord("login", flow.googleState, 600, before);
  const code = await app.finish(flow);
  await checkRecord("code", code, 60, before);
  await db.exec("UPDATE records SET expires = 0 WHERE kind = 'code'");
  assert.equal((await app.exchange(code, flow.verifier)).status, 400);
  const token = await app.login("first");
  await checkRecord("session", token, 180 * 86400, before);
  await db.exec("UPDATE records SET expires = ? WHERE kind = 'session'", now() + 60);
  const touched = now();
  assert.equal((await app.list(token)).status, 200);
  await checkRecord("session", token, 180 * 86400, touched);
  await db.exec("UPDATE records SET expires = 0 WHERE kind = 'session'");
  assert.equal((await app.list(token)).status, 401);
  await app.start();
  assert.deepEqual(await db.exec("SELECT kind FROM records"), [{ kind: "login" }]);
});
