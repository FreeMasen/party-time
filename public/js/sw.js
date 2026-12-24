// The service worker for browser notifications (see src/push.rs): shows
// each one the site pushes, and opens its page when it's tapped. Served at
// /sw.js so it can open any page of the site. It caches nothing.
"use strict";

self.addEventListener("push", (event) => {
    let note = {};
    try {
        note = event.data ? event.data.json() : {};
    } catch {
        note = { body: event.data ? event.data.text() : "" };
    }
    const title = note.title || "News about your parties";
    event.waitUntil(self.registration.showNotification(title, {
        body: note.body || "",
        tag: note.tag || undefined,
        // A new one with the same tag (the same party) still gets noticed.
        renotify: Boolean(note.tag),
        data: { url: note.url || "/" },
    }));
});

self.addEventListener("notificationclick", (event) => {
    event.notification.close();
    const url = new URL(event.notification.data?.url || "/", self.location.origin).href;
    event.waitUntil((async () => {
        const open = await self.clients.matchAll({ type: "window", includeUncontrolled: true });
        const same = open.find((c) => c.url === url);
        if (same) return same.focus();
        return self.clients.openWindow(url);
    })());
});

// A push service that renews a subscription: keep the site up to date.
self.addEventListener("pushsubscriptionchange", (event) => {
    event.waitUntil((async () => {
        const options = event.oldSubscription?.options;
        if (!options) return;
        const sub = await self.registration.pushManager.subscribe(options);
        await fetch("/me/push", {
            method: "POST",
            credentials: "same-origin",
            headers: { "Content-Type": "application/json" },
            body: JSON.stringify(sub.toJSON()),
        });
    })());
});
