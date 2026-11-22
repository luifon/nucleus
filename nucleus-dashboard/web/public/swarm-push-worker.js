// The honest decider owns its closed texts; a controller of that public
// machine can send arbitrary bounded notification text (ADR-049 section 2.2).
// The subscribing browser, never the sender, owns the click address.
self.addEventListener("push", event => {
  const text = event.data?.text() ?? "";
  if (!text.startsWith("Nucleus") || text.length > 1000 || /[\r\n]/.test(text)) return;
  const url = new URL("/swarm", self.location.origin);
  event.waitUntil(self.registration.showNotification("Nucleus", {body:text, tag:"nucleus-no-primary", data:{url:url.href}}));
});
self.addEventListener("notificationclick", event => {
  event.notification.close();
  const url = new URL(event.notification.data.url);
  if (url.origin === self.location.origin && url.pathname === "/swarm" && !url.search && !url.hash) event.waitUntil(self.clients.openWindow(url.href));
});
