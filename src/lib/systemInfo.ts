import type { SystemInfoResponse, WsServerEvent } from '../types/api';

/** Use the address actually announced by the server. An unrelated settings
 * update carries no discovery result. Older servers only send the toggle. */
export function applySettingsChange(
  info: SystemInfoResponse | null,
  { settings, mdns }: Extract<WsServerEvent, { type: 'settings_changed' }>,
): SystemInfoResponse | null {
  if (!info) return null;
  const active = settings.mdns_enabled && (mdns?.active ?? info.mdns_active);
  return {
    ...info,
    desktop_pin_lock: settings.desktop_pin_lock,
    mdns_enabled: settings.mdns_enabled,
    mdns_active: active,
    mdns_url: active ? (mdns ? mdns.url : info.mdns_url) : null,
  };
}
