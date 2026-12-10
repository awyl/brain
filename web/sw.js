// Shows Web Push notifications (reminders, src/reminders.rs); a tap opens the app on the reminder's chat.
self.addEventListener('push', e => {
  const d = e.data ? e.data.json() : {};
  e.waitUntil(self.registration.showNotification(d.title || 'Brain', { body: d.body || '', data: { chat: d.chat || null } }));
});
self.addEventListener('notificationclick', e => {
  e.notification.close();
  const chat = e.notification.data?.chat;
  e.waitUntil(clients.matchAll({ type: 'window' }).then(ws => {
    if (!ws.length) return clients.openWindow(chat ? './?chat=' + encodeURIComponent(chat) : './');
    if (chat) ws[0].postMessage({ chat });
    return ws[0].focus();
  }));
});
