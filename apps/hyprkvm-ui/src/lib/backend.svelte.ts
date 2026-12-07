// The backend as the pages see it: connection state, the latest snapshot,
// and explicit actions. Every action goes through a Tauri command; pages
// never talk to the backend or the filesystem directly.

import { invoke } from '@tauri-apps/api/core';
import { listen } from '@tauri-apps/api/event';
import type {
  AudioTarget,
  Connection,
  Controller,
  FieldError,
  FileTransfer,
  NotificationSetup,
  PairingCode,
  PhonePairingUpdate,
  SettingsDraft,
  SettingsView,
  Snapshot,
  PhoneGrant,
  PhoneMediaAction,
  TransferAction,
  UiError,
  UiState
} from './types';

export const backend = $state<{
  connection: Connection;
  snapshot: Snapshot | null;
  offlineConfig: string | null;
  /** Bumped when the backend says it's restarting, so pages reload settings. */
  restarts: number;
  /** Recent file transfers with phones, newest first. */
  transfers: FileTransfer[];
}>({ connection: { status: 'connecting' }, snapshot: null, offlineConfig: null, restarts: 0, transfers: [] });

let started = false;

/** Subscribes once per page load. */
export async function connectBackend(): Promise<void> {
  if (started) return;
  started = true;
  await listen<Connection>('backend://connection', (event) => {
    const was = backend.connection.status;
    backend.connection = event.payload;
    if (event.payload.status === 'connected') {
      backend.offlineConfig = event.payload.hello.config_path;
      if (was !== 'connected') backend.restarts += 1;
    } else {
      backend.snapshot = null;
      backend.transfers = [];
    }
  });
  await listen<FileTransfer[]>('backend://transfers', (event) => {
    backend.transfers = event.payload;
  });
  await listen<Snapshot>('backend://snapshot', (event) => {
    backend.snapshot = event.payload;
  });
  const state = await invoke<UiState>('ui_state');
  backend.connection = state.connection;
  backend.snapshot = state.snapshot;
  backend.offlineConfig = state.offline_config;
  backend.transfers = state.transfers;
}

export function onPhonePairing(handler: (update: PhonePairingUpdate) => void) {
  return listen<PhonePairingUpdate>('backend://phone-pairing', (event) => handler(event.payload));
}

/** Turns whatever a command threw into a UiError. */
export function asError(error: unknown): UiError {
  if (error && typeof error === 'object' && 'message' in error) return error as UiError;
  return { kind: 'failed', message: String(error) };
}

export const actions = {
  setInputForwarding: (enabled: boolean) => invoke<void>('set_input_forwarding', { enabled }),
  setController: (controller: Controller) => invoke<void>('set_controller', { controller }),
  setAudio: (target: AudioTarget) => invoke<void>('set_audio', { target }),
  disconnect: () => invoke<void>('disconnect_peer'),
  reconnect: () => invoke<void>('reconnect_peer'),
  armComputerPairing: () => invoke<void>('arm_computer_pairing'),
  startPhonePairing: () => invoke<PairingCode>('start_phone_pairing'),
  cancelPhonePairing: () => invoke<void>('cancel_phone_pairing'),
  unpairPhone: (name: string) => invoke<void>('unpair_phone', { name }),
  loadSettings: () => invoke<SettingsView>('load_settings'),
  validateSettings: (draft: SettingsDraft) => invoke<FieldError[]>('validate_settings', { draft }),
  saveSettings: (draft: SettingsDraft, base: SettingsDraft) =>
    invoke<{ restarting: boolean }>('save_settings', { draft, base }),
  getAutostart: () => invoke<boolean | null>('get_autostart'),
  setAutostart: (enabled: boolean) => invoke<void>('set_autostart', { enabled }),
  getNotifications: () => invoke<NotificationSetup | null>('get_notifications'),
  installNotificationBridge: (shellPath: string) =>
    invoke<string>('install_notification_bridge', { shellPath }),
  diagnostics: () => invoke<string>('diagnostics'),
  quitBackend: () => invoke<void>('quit_backend'),
  startBackend: () => invoke<string>('start_backend'),
  openLog: () => invoke<void>('open_log'),
  openPhonePairing: () => invoke<void>('open_phone_pairing'),
  sendClipboardToPhone: (fingerprint: string) => invoke<string>('send_clipboard_to_phone', { fingerprint }),
  stopPhoneView: (fingerprint: string) => invoke<void>('stop_phone_view', { fingerprint }),
  phoneMedia: (fingerprint: string, playerId: number, action: PhoneMediaAction) =>
    invoke<void>('phone_media_command', { fingerprint, playerId, action }),
  /** Live and saved; turning one off stops it on the phone first. */
  setPhoneGrant: (fingerprint: string, grant: PhoneGrant, enabled: boolean) =>
    invoke<void>('set_phone_grant', { fingerprint, grant, enabled }),
  /** Opens the desktop's file chooser; null if it was cancelled. */
  sendFilesToPhone: (fingerprint: string, name: string) =>
    invoke<string | null>('send_files_to_phone', { fingerprint, name }),
  chooseDownloadFolder: () => invoke<string | null>('choose_download_folder'),
  transferAction: (id: string, action: TransferAction) => invoke<void>('transfer_action', { id, action }),
  setFilesAutoAccept: (enabled: boolean) => invoke<void>('set_files_auto_accept', { enabled }),
  /** A received file by index, or the folder with no index. */
  openReceived: (id: string, index?: number) => invoke<void>('open_received', { id, index: index ?? null }),
  closeFilesPopup: () => invoke<void>('close_files_popup')
};
