export interface AndroidBgBridge {
  hasBackgroundService?(): boolean;
  takePendingNav?(): string;
  isIgnoringBatteryOptimizations?(): boolean;
  requestIgnoreBatteryOptimizations?(): void;
  openAppNotificationSettings?(): void;
  openAppDetailsSettings?(): void;
  syncBackgroundPrefs?(enabled: boolean, backToBg: boolean, excludeRecents: boolean): void;
  getDeviceManufacturer?(): string;
}

export function getAndroidBridge(): AndroidBgBridge | undefined {
  if (typeof window === 'undefined') return undefined;
  return (window as unknown as { YiConsoleAndroid?: AndroidBgBridge }).YiConsoleAndroid;
}

export function hasAndroidBg(): boolean {
  try {
    return getAndroidBridge()?.hasBackgroundService?.() === true;
  } catch {
    return false;
  }
}
