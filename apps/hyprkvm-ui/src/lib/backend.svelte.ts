// The backend as the pages see it: connection state, the latest snapshot,
// and explicit actions. Protocol actions route through one `control_request`
// Tauri command; desktop-local operations use their dedicated commands.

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
  PhoneGrant,
  PhoneMediaAction,
  PhonePairingUpdate,
  Reply,
  Request,
  SettingsDraft,
  SettingsView,
  Snapshot,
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

async function controlRequest<T extends Reply['type']>(
  request: Request,
  expected: T
): Promise<Extract<Reply, { type: T }>> {
  const reply = await invoke<Reply>('control_request', { request });
  if (reply.type !== expected) {
    throw { kind: 'failed', message: `unexpected reply from the backend: ${reply.type}` } satisfies UiError;
  }
  return reply as Extract<Reply, { type: T }>;
}

async function controlDone(request: Request): Promise<void> {
  await controlRequest(request, 'done');
}

export const actions = {
  setInputForwarding: (enabled: boolean) => controlDone({ type: 'set_input_forwarding', enabled }),
  setController: (controller: Controller) => controlDone({ type: 'set_controller', controller }),
  setAudio: (target: AudioTarget) => controlDone({ type: 'set_audio', target }),
  disconnect: () => controlDone({ type: 'disconnect' }),
  reconnect: () => controlDone({ type: 'reconnect' }),
  armComputerPairing: () => controlDone({ type: 'arm_computer_pairing' }),
  startPhonePairing: () => invoke<PairingCode>('start_phone_pairing'),
  cancelPhonePairing: () => controlDone({ type: 'cancel_phone_pairing' }),
  unpairPhone: (name: string) => controlDone({ type: 'unpair_phone', name }),
  loadSettings: async (): Promise<SettingsView> => {
    const { type: _, ...view } = await controlRequest({ type: 'settings' }, 'settings');
    return view;
  },
  validateSettings: async (draft: SettingsDraft): Promise<FieldError[]> =>
    (await controlRequest({ type: 'validate_settings', draft }, 'validation')).errors,
  saveSettings: async (draft: SettingsDraft, base: SettingsDraft): Promise<{ restarting: boolean }> => ({
    restarting: (await controlRequest({ type: 'save_settings', draft, base }, 'saved')).restarting
  }),
  getAutostart: async (): Promise<boolean | null> =>
    (await controlRequest({ type: 'autostart' }, 'autostart')).enabled,
  setAutostart: (enabled: boolean) => controlDone({ type: 'set_autostart', enabled }),
  getNotifications: async (): Promise<NotificationSetup | null> =>
    (await controlRequest({ type: 'notifications' }, 'notifications')).setup,
  installNotificationBridge: async (shellPath: string): Promise<string> =>
    (await controlRequest({ type: 'install_notification_bridge', shell_path: shellPath }, 'message')).text,
  diagnostics: () => invoke<string>('diagnostics'),
  quitBackend: () => controlDone({ type: 'quit' }),
  startBackend: () => invoke<string>('start_backend'),
  openLog: () => invoke<void>('open_log'),
  openPhonePairing: () => invoke<void>('open_phone_pairing'),
  sendClipboardToPhone: async (fingerprint: string): Promise<string> =>
    (await controlRequest({ type: 'send_clipboard_to_phone', fingerprint }, 'message')).text,
  stopPhoneView: (fingerprint: string) => controlDone({ type: 'stop_phone_view', fingerprint }),
  phoneMedia: (fingerprint: string, playerId: number, action: PhoneMediaAction) =>
    controlDone({ type: 'phone_media_command', fingerprint, player_id: playerId, action }),
  /** Live and saved; turning one off stops it on the phone first. */
  setPhoneGrant: async (fingerprint: string, grant: PhoneGrant, enabled: boolean): Promise<void> => {
    const reply = await invoke<Reply>('control_request', {
      request: { type: 'set_phone_grant', fingerprint, grant, enabled } satisfies Request
    });
    if (reply.type !== 'done' && reply.type !== 'message') {
      throw { kind: 'failed', message: `unexpected reply from the backend: ${reply.type}` } satisfies UiError;
    }
  },
  /** Opens the desktop's file chooser; null if it was cancelled. */
  sendFilesToPhone: (fingerprint: string, name: string) =>
    invoke<string | null>('send_files_to_phone', { fingerprint, name }),
  chooseDownloadFolder: () => invoke<string | null>('choose_download_folder'),
  transferAction: (id: string, action: TransferAction) =>
    controlDone({ type: 'transfer_action', id, action }),
  setFilesAutoAccept: (enabled: boolean) => controlDone({ type: 'set_files_auto_accept', enabled }),
  /** A received file by index, or the folder with no index. */
  openReceived: (id: string, index?: number) => invoke<void>('open_received', { id, index: index ?? null }),
  closeFilesPopup: () => invoke<void>('close_files_popup')
};
