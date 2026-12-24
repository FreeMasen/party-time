// Browser notifications on /me: turning them on and off in this browser.
// The server's half is in src/push.rs and src/web.rs; the service worker
// that shows them is sw.js. What each kind sends is chosen in the table
// below these buttons, which works without this script.
"use strict";
(() => {
    const box = document.getElementById("push-browser");
    if (!box) return;
    const here = document.getElementById("push-here");
    const on = document.getElementById("push-on");
    const off = document.getElementById("push-off");
    const say = (text) => { here.textContent = text; };

    const toBytes = (s) => {
        const b64 = s.replace(/-/g, "+").replace(/_/g, "/");
        const bin = atob(b64 + "===".slice((b64.length + 3) % 4));
        return Uint8Array.from(bin, (c) => c.charCodeAt(0));
    };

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

    const blocked = "This browser is blocking notifications from this site. Allow them in its settings for this site, then reload.";

    function show(subscribed) {
        on.hidden = subscribed;
        off.hidden = !subscribed;
        say(subscribed ? "They're on in this browser." : "");
    }

    if (!("serviceWorker" in navigator) || !("PushManager" in window) || !("Notification" in window)) {
        say("This browser can't show notifications from websites.");
        return;
    }

    (async () => {
        let reg;
        try {
            reg = await navigator.serviceWorker.register("/sw.js");
        } catch {
            say("This browser can't show notifications from this site (they need a secure https address).");
            return;
        }
        const sub = await reg.pushManager.getSubscription();
        if (sub) {
            // Tie it to this sign-in again (say, after signing out and back in).
            post("/me/push", sub.toJSON()).catch(() => {});
            show(true);
        } else if (Notification.permission === "denied") {
            say(blocked);
        } else {
            show(false);
        }

        on.addEventListener("click", async () => {
            on.disabled = true;
            try {
                if (await Notification.requestPermission() !== "granted") {
                    say(blocked);
                    return;
                }
                say("Turning them on…");
                const sub = await reg.pushManager.subscribe({
                    userVisibleOnly: true,
                    applicationServerKey: toBytes(box.dataset.key),
                });
                await post("/me/push", sub.toJSON());
                show(true);
            } catch (e) {
                say(e.message || "That didn't work. Try again?");
            } finally {
                on.disabled = false;
            }
        });

        off.addEventListener("click", async () => {
            off.disabled = true;
            try {
                const sub = await reg.pushManager.getSubscription();
                if (sub) {
                    await post("/me/push/delete", { endpoint: sub.endpoint });
                    await sub.unsubscribe();
                }
                show(false);
                say("They're off in this browser.");
            } catch (e) {
                say(e.message || "That didn't work. Try again?");
            } finally {
                off.disabled = false;
            }
        });
    })();
})();
