import { DurableObject } from "cloudflare:workers";

const issuer = "https://keeps.moderns.dev";
const redirectURI = issuer + "/auth/callback";
const cookieName = "__Host-keeps-login";
const loginTTL = 600;
const sessionTTL = 180 * 86400;
const tokenPattern = /^[A-Za-z0-9_-]{43}$/;
const encoder = new TextEncoder();
const now = () => Math.floor(Date.now() / 1000);

export class Store extends DurableObject {
  constructor(ctx, env) {
    super(ctx, env);
    this.sql = ctx.storage.sql;
    this.sql.exec(`CREATE TABLE IF NOT EXISTS records (
      kind TEXT, digest TEXT, value TEXT, expires INTEGER,
      PRIMARY KEY (kind, digest)
    )`);
    this.sql.exec("CREATE INDEX IF NOT EXISTS expiry ON records(expires)");
  }

  save(kind, digest, value, ttl) {
    const time = now();
    this.sql.exec("DELETE FROM records WHERE expires <= ?", time);
    this.sql.exec("INSERT INTO records VALUES (?, ?, ?, ?)", kind, digest, JSON.stringify(value), time + ttl);
  }

  consume(kind, digest) {
    const [row] = this.sql.exec(
      "DELETE FROM records WHERE kind = ? AND digest = ? AND expires > ? RETURNING value",
      kind, digest, now()
    ).toArray();
    return row ? JSON.parse(row.value) : null;
  }

  session(digest) {
    const time = now();
    const [row] = this.sql.exec(
      "UPDATE records SET expires = ? WHERE kind = 'session' AND digest = ? AND expires > ? RETURNING value",
      time + sessionTTL, digest, time
    ).toArray();
    return row ? JSON.parse(row.value) : null;
  }
}

function base64url(bytes) {
  return btoa(String.fromCharCode(...new Uint8Array(bytes)))
    .replaceAll("+", "-").replaceAll("/", "_").replace(/=+$/, "");
}

function randomToken() {
  return base64url(crypto.getRandomValues(new Uint8Array(32)));
}

async function digest(value) {
  return base64url(await crypto.subtle.digest("SHA-256", encoder.encode(value)));
}

function parseJSON(text) {
  try {
    return JSON.parse(text);
  } catch (error) {
    if (error instanceof SyntaxError) return null;
    throw error;
  }
}

function nonempty(value) {
  return typeof value === "string" && value.trim().length > 0;
}

function validID(id) {
  return nonempty(id) && id !== "." && id !== ".." && !/[\s\p{Cc}/\\?#]/u.test(id);
}

function validEmail(email) {
  return typeof email === "string" && /^[^\s@]+@[^\s@]+$/.test(email);
}

function validBaseURL(value) {
  if (!nonempty(value) || !/^https?:\/\/[^\s\\?#]+$/i.test(value) || !URL.canParse(value)) return false;
  const url = new URL(value);
  return !url.username && !url.password;
}

function directoryFrom(secret) {
  const directory = parseJSON(secret);
  if (!Array.isArray(directory?.families) || !Array.isArray(directory.libraries)) return null;
  const families = new Set();
  const libraries = new Set();
  for (const family of directory.families) {
    if (!validID(family?.id) || families.has(family.id) || !nonempty(family.name) ||
        !Array.isArray(family.members) || !family.members.every(validEmail)) return null;
    families.add(family.id);
  }
  for (const library of directory.libraries) {
    if (!validID(library?.id) || libraries.has(library.id) || !nonempty(library.name) ||
        !validID(library.libraryID) || !families.has(library.familyID) ||
        !validBaseURL(library.baseURL)) return null;
    libraries.add(library.id);
  }
  return directory;
}

function accessible(directory, account) {
  const email = account.email.toLowerCase();
  const families = directory.families
    .filter(group => group.members.some(member => member.toLowerCase() === email))
    .map(({ id, name, members }) => ({ id, name, members }));
  const ids = new Set(families.map(group => group.id));
  const libraries = directory.libraries
    .filter(library => ids.has(library.familyID))
    .map(({ id, name, libraryID, baseURL, familyID }) => ({ id, name, libraryID, baseURL, familyID }));
  return { account, families, libraries };
}

function failure(status, code, message) {
  return Response.json({ detail: { code, message } }, { status });
}

function redirect(location, cookie, ttl) {
  return new Response(null, {
    status: 302,
    headers: {
      Location: location,
      "Set-Cookie": `${cookieName}=${cookie}; Path=/; Max-Age=${ttl}; Secure; HttpOnly; SameSite=Lax`,
    },
  });
}

async function start(query, env, store) {
  const state = query.get("state");
  const challenge = query.get("code_challenge");
  if (!state || !/^[A-Za-z0-9._~-]{1,256}$/.test(state) || !tokenPattern.test(challenge)) {
    return failure(400, "invalid_request", "Invalid state or S256 challenge");
  }
  const googleState = randomToken();
  const nonce = randomToken();
  const verifier = randomToken();
  const cookie = randomToken();
  await store.save("login", await digest(googleState), {
    state, challenge, nonce, verifier, browser: await digest(cookie),
  }, loginTTL);
  const params = new URLSearchParams({
    client_id: env.GOOGLE_CLIENT_ID,
    redirect_uri: redirectURI,
    response_type: "code",
    scope: "openid email",
    prompt: "select_account",
    state: googleState,
    nonce,
    code_challenge: await digest(verifier),
    code_challenge_method: "S256",
  });
  return redirect("https://accounts.google.com/o/oauth2/v2/auth?" + params, cookie, loginTTL);
}

function googleClaims(token) {
  if (typeof token !== "string") return null;
  const parts = token.split(".");
  if (parts.length !== 3 || !/^[A-Za-z0-9_-]+$/.test(parts[1])) return null;
  const payload = parts[1].replaceAll("-", "+").replaceAll("_", "/");
  if (payload.length % 4 === 1) return null;
  const bytes = Uint8Array.from(atob(payload), c => c.charCodeAt(0));
  return parseJSON(new TextDecoder().decode(bytes));
}

async function googleAccount(env, code, login) {
  const response = await fetch("https://oauth2.googleapis.com/token", {
    method: "POST",
    redirect: "manual",
    body: new URLSearchParams({
      grant_type: "authorization_code",
      client_id: env.GOOGLE_CLIENT_ID,
      client_secret: env.GOOGLE_CLIENT_SECRET,
      redirect_uri: redirectURI,
      code,
      code_verifier: login.verifier,
    }),
  });
  if (!response.ok) {
    console.error("Google token exchange failed", response.status, parseJSON(await response.text())?.error);
    return null;
  }
  const claims = googleClaims(parseJSON(await response.text())?.id_token);
  if (!["https://accounts.google.com", "accounts.google.com"].includes(claims?.iss) ||
      claims.aud !== env.GOOGLE_CLIENT_ID || !Number.isSafeInteger(claims.exp) ||
      claims.exp <= now() || claims.nonce !== login.nonce || claims.email_verified !== true ||
      !nonempty(claims.sub) || !validEmail(claims.email)) return null;
  return { id: claims.sub, email: claims.email };
}

async function callback(request, query, env, store, directory) {
  const state = query.get("state");
  const login = tokenPattern.test(state) && await store.consume("login", await digest(state));
  if (!login) return failure(400, "invalid_request", "Invalid or expired login state");
  const finish = result => redirect("keeps-auth://callback?" +
    new URLSearchParams({ ...result, state: login.state }), "", 0);
  const cookie = request.headers.get("Cookie")?.split(";").map(item => item.trim())
    .find(item => item.startsWith(cookieName + "="))?.slice(cookieName.length + 1);
  if (!cookie || await digest(cookie) !== login.browser) return finish({ error: "login_failed" });
  if (query.get("error") === "access_denied") return finish({ error: "access_denied" });
  if (query.has("error") || !query.get("code")) return finish({ error: "login_failed" });
  const account = await googleAccount(env, query.get("code"), login);
  if (!account) return finish({ error: "login_failed" });
  if (!accessible(directory, account).families.length) return finish({ error: "not_authorized" });
  const code = randomToken();
  await store.save("code", await digest(code), { account, challenge: login.challenge }, 60);
  return finish({ code });
}

async function exchange(request, store, directory) {
  const body = parseJSON(await request.text());
  const invalid = () => failure(400, "invalid_grant", "Invalid code or verifier");
  if (typeof body?.code !== "string" || !tokenPattern.test(body.code)) return invalid();
  const grant = await store.consume("code", await digest(body.code));
  if (!grant || typeof body.codeVerifier !== "string" ||
      !/^[A-Za-z0-9._~-]{43,128}$/.test(body.codeVerifier) ||
      await digest(body.codeVerifier) !== grant.challenge ||
      !accessible(directory, grant.account).families.length) return invalid();
  const sessionToken = randomToken();
  await store.save("session", await digest(sessionToken), grant.account, sessionTTL);
  return Response.json({ sessionToken, account: grant.account });
}

async function issue(secret, account, library) {
  const jwk = parseJSON(secret);
  if (jwk?.kty !== "OKP" || jwk.crv !== "Ed25519" || !jwk.d) {
    return failure(500, "invalid_signing_key", "Invalid SIGNING_KEY");
  }
  const key = await crypto.subtle.importKey("jwk", jwk, "Ed25519", false, ["sign"]);
  const iat = now();
  const exp = iat + 86400;
  const encode = value => base64url(encoder.encode(JSON.stringify(value)));
  const header = encode({ alg: "EdDSA", typ: "JWT" });
  const payload = encode({ iss: issuer, aud: library.id, sub: account.id, iat, exp });
  const input = header + "." + payload;
  const signature = await crypto.subtle.sign("Ed25519", key, encoder.encode(input));
  return Response.json({ accessToken: input + "." + base64url(signature), expiresAt: exp });
}

async function route(request, env) {
  const { pathname, searchParams } = new URL(request.url);
  const store = env.STORE.getByName("auth");
  const directory = directoryFrom(env.DIRECTORY);
  if (!directory) return failure(500, "invalid_directory", "Invalid DIRECTORY configuration");
  const path = request.method + " " + pathname;
  if ((path === "GET /auth/start" || path === "GET /auth/callback") &&
      (!nonempty(env.GOOGLE_CLIENT_ID) || !nonempty(env.GOOGLE_CLIENT_SECRET))) {
    return failure(500, "invalid_configuration", "Google client credentials are missing");
  }
  if (path === "GET /auth/start") return start(searchParams, env, store);
  if (path === "GET /auth/callback") return callback(request, searchParams, env, store, directory);
  if (path === "POST /auth/token") return exchange(request, store, directory);

  const match = /^POST \/v1\/libraries\/([^/]+)\/token$/.exec(path);
  const signout = path === "POST /auth/signout";
  if (!match && !signout && path !== "GET /v1/libraries") {
    return failure(404, "not_found", "Route not found");
  }
  const token = /^Bearer ([A-Za-z0-9_-]{43})$/.exec(request.headers.get("Authorization"))?.[1];
  const hash = token && await digest(token);
  const account = hash && await (signout ? store.consume("session", hash) : store.session(hash));
  if (!account) return failure(401, "unauthorized", "Valid session required");
  if (signout) return new Response(null, { status: 204 });
  const visible = accessible(directory, account);
  if (!match) return Response.json(visible);
  let id;
  try {
    id = decodeURIComponent(match[1]);
  } catch (error) {
    if (!(error instanceof URIError)) throw error;
    return failure(400, "invalid_request", "Invalid library ID encoding");
  }
  const library = visible.libraries.find(item => item.id === id);
  if (!library) return failure(404, "not_found", "Library not found");
  return issue(env.SIGNING_KEY, account, library);
}

export default {
  async fetch(request, env) {
    let response;
    try {
      response = await route(request, env);
    } catch (error) {
      console.error(error);
      response = failure(500, "internal_error", "Login service failed");
    }
    response.headers.set("Cache-Control", "no-store");
    return response;
  },
};
