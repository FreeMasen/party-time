// Passkeys: the browser half of adding one (/me) and signing in with one
// (the sign-in page). The server's half, and what it checks, is in
// src/passkey.rs; the endpoints are in src/web.rs. This is the site's only
// script, and pages work without it (links and email sign-in).
"use strict";
(() => {
    const toBytes = (s) => {
        const b64 = s.replace(/-/g, "+").replace(/_/g, "/");
        const bin = atob(b64 + "===".slice((b64.length + 3) % 4));
        return Uint8Array.from(bin, (c) => c.charCodeAt(0));
    };
    const toText = (buf) =>
        btoa(String.fromCharCode(...new Uint8Array(buf))).replace(/\+/g, "-").replace(/\//g, "_").replace(/=+$/, "");

    async function post(url, body) {
        const r = await fetch(url, {
            method: "POST",
            credentials: "same-origin",
            headers: { "Content-Type": "application/json" },
            body: JSON.stringify(body),
        });
        const json = await r.json().catch(() => ({}));
        if (!r.ok) throw new Error(json.error || "Something went wrong. Try again?");
        return json;
    }

    // A name for the passkey on /me, from what the browser says it runs on.
    function deviceName() {
        const ua = navigator.userAgent;
        for (const [pattern, name] of [[/iPhone/, "iPhone"], [/iPad/, "iPad"], [/Android/, "Android phone"],
            [/Macintosh/, "Mac"], [/Windows/, "Windows computer"], [/CrOS/, "Chromebook"], [/Linux/, "Linux computer"]]) {
            if (pattern.test(ua)) return name;
        }
        return "Passkey";
    }

    async function add() {
        const start = await post("/passkeys/register/start", {});
        const o = start.publicKey;
        o.challenge = toBytes(o.challenge);
        o.user.id = toBytes(o.user.id);
        o.excludeCredentials = (o.excludeCredentials || []).map((c) => ({ ...c, id: toBytes(c.id) }));
        const cred = await navigator.credentials.create({ publicKey: o });
        const done = await post("/passkeys/register/finish", {
            challengeId: start.challengeId,
            id: toText(cred.rawId),
            clientDataJSON: toText(cred.response.clientDataJSON),
            attestationObject: toText(cred.response.attestationObject),
            name: deviceName(),
        });
        location.href = done.redirect;
    }

    async function signIn(form) {
        const start = await post("/passkeys/login/start", {});
        const o = start.publicKey;
        o.challenge = toBytes(o.challenge);
        const cred = await navigator.credentials.get({ publicKey: o });
        const r = cred.response;
        const done = await post("/passkeys/login/finish", {
            challengeId: start.challengeId,
            id: toText(cred.rawId),
            clientDataJSON: toText(r.clientDataJSON),
            authenticatorData: toText(r.authenticatorData),
            signature: toText(r.signature),
            next: form.elements.next ? form.elements.next.value : "",
        });
        location.href = done.redirect;
    }

    for (const form of document.querySelectorAll("form[data-passkey]")) {
        if (!window.PublicKeyCredential) {
            form.hidden = true;
            const note = form.parentElement.querySelector(".passkey-unsupported");
            if (note) note.hidden = false;
            continue;
        }
        const status = form.querySelector(".passkey-status");
        form.addEventListener("submit", async (event) => {
            event.preventDefault();
            const button = form.querySelector("button");
            button.disabled = true;
            status.hidden = true;
            try {
                await (form.dataset.passkey === "register" ? add() : signIn(form));
            } catch (err) {
                status.textContent = err.name === "NotAllowedError"
                    ? "Cancelled, or no passkey was chosen."
                    : err.name === "InvalidStateError"
                        ? "This device already has a passkey for you here."
                        : err.message;
                status.hidden = false;
            } finally {
                button.disabled = false;
            }
        });
    }
})();
