// The push has no content, so the notification says nothing about the request.
self.addEventListener("push", (event) => {
  event.waitUntil(
    self.registration.showNotification("Deskdive needs your approval", {
      body: "Tap to see what it wants to do.",
      icon: "/icon-192.png",
      tag: "approval",
      renotify: true,
    }),
  );
});

self.addEventListener("notificationclick", (event) => {
  event.notification.close();
  event.waitUntil(
    (async () => {
      const [page] = await self.clients.matchAll({ type: "window", includeUncontrolled: true });
      return page ? page.focus() : self.clients.openWindow("/");
    })(),
  );
});
