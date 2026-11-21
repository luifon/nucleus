self.addEventListener("push", event => {
  const text = event.data?.text() ?? "";
  if (!text.startsWith("Nucleus") || text.length > 1000) return;
  let url;
  try { url = new URL(text.slice(text.lastIndexOf(" ")+1)); } catch { return; }
  if (url.origin !== self.location.origin || url.pathname !== "/swarm" || url.search || url.hash) return;
  event.waitUntil(self.registration.showNotification("Nucleus", {body:text, tag:"nucleus-no-primary", data:{url:url.href}}));
});
self.addEventListener("notificationclick", event => {
  event.notification.close();
  const url = new URL(event.notification.data.url);
  if (url.origin === self.location.origin && url.pathname === "/swarm") event.waitUntil(self.clients.openWindow(url.href));
});
