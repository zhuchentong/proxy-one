import { describe, expect, it } from 'vitest';

import { parseHostMessage } from '../protocol';

describe('Host 消息解析', () => {
  it('解析 hello / status / state / logs_snapshot / event / result', () => {
    expect(
      parseHostMessage({
        kind: 'hello',
        wire_version: 1,
        host_version: '0.4.0',
        capabilities: ['state', 'logs', 123, 'action'],
        future_field: true,
      }),
    ).toEqual({
      kind: 'hello',
      wire_version: 1,
      host_version: '0.4.0',
      capabilities: ['state', 'logs', 'action'],
    });

    expect(
      parseHostMessage({
        kind: 'status',
        state: 'connected',
        daemon_version: '0.4.0',
        daemon_instance: 42,
        future_field: 'ignored',
      }),
    ).toEqual({
      kind: 'status',
      state: 'connected',
      daemon_version: '0.4.0',
      daemon_instance: 42,
    });

    const parsedState = parseHostMessage({
      kind: 'state',
      state: {
        runtime_view: { daemon_version: '0.4.0' },
        config: { tun: { enabled: false } },
        cfg_path: '/tmp/config.db',
        warnings: [],
        config_revision: 3,
        log_epoch: 2,
        notices: [{ id: 1, text: 'hello' }],
        unknown_nested_field: { anything: true },
      },
    });
    expect(parsedState?.kind).toBe('state');
    if (parsedState?.kind === 'state') {
      expect(parsedState.state.config_revision).toBe(3);
      expect(parsedState.state.notices).toHaveLength(1);
    }

    expect(
      parseHostMessage({
        kind: 'logs_snapshot',
        epoch: 3,
        entries: [
          { time: '12:00:00', level: 'Info', msg: 'ok', extra: 1 },
          { time: '12:00:01', level: 'future_level', msg: 'fallback' },
          'not an object',
        ],
        extra: true,
      }),
    ).toEqual({
      kind: 'logs_snapshot',
      epoch: 3,
      entries: [
        { time: '12:00:00', level: 'Info', msg: 'ok' },
        { time: '12:00:01', level: 'Info', msg: 'fallback' },
      ],
    });

    expect(
      parseHostMessage({
        kind: 'event',
        event: { type: 'state_event', view: { phase: 'Running' } },
        extra: 'ignored',
      }),
    ).toEqual({
      kind: 'event',
      event: { type: 'state_event', view: { phase: 'Running' } },
    });

    expect(
      parseHostMessage({
        kind: 'result',
        id: 4,
        ok: true,
        result: { message: 'done', revision: 2 },
        extra: 1,
      }),
    ).toEqual({
      kind: 'result',
      id: 4,
      ok: true,
      result: { message: 'done', revision: 2 },
    });

    expect(
      parseHostMessage({
        kind: 'result',
        id: 5,
        ok: false,
        error: { code: 'forbidden', message: '需要在桌面端操作', extra: 1 },
      }),
    ).toEqual({
      kind: 'result',
      id: 5,
      ok: false,
      error: { code: 'forbidden', message: '需要在桌面端操作' },
    });
  });

  it('未知 kind、非法结构与未来事件被安全处理', () => {
    expect(parseHostMessage({ kind: 'future_kind', value: 1 })).toBeNull();
    expect(parseHostMessage({ kind: 'status', state: 'weird' })).toBeNull();
    expect(parseHostMessage({ kind: 'state', state: 'not an object' })).toBeNull();
    expect(parseHostMessage({ kind: 'result', ok: true })).toBeNull();
    expect(parseHostMessage(null)).toBeNull();
    expect(parseHostMessage('hello')).toBeNull();
    expect(parseHostMessage({ kind: 1 })).toBeNull();

    expect(
      parseHostMessage({ kind: 'event', event: { type: 'future_event', payload: { x: 1 } } }),
    ).toEqual({
      kind: 'event',
      event: { type: 'future_event', payload: { x: 1 } },
    });
    expect(parseHostMessage({ kind: 'event', event: { no_type: true } })).toBeNull();
  });
});
