import type { PlayerState, WsAction, WsMessage } from "@/core/types";
import type { WsStatus } from "@/core/ws";

/**
 * The output set to request so this device gets its speaker role back after a
 * reconnect, or null when it should stay as the server has it.
 *
 * The server drops a disconnected socket from the active outputs, so absence
 * from the first state of a new connection is transport fallout, not an
 * operator choice. A one-output room that another speaker took over in the
 * meantime is left alone.
 */
export function outputsToRejoin(
  state: Pick<PlayerState, "active_output_device_ids" | "multiple_outputs">,
  deviceId: string,
): string[] | null {
  const active = state.active_output_device_ids;
  if (active.includes(deviceId)) return null;
  if (!state.multiple_outputs && active.length > 0) return null;
  return [...active, deviceId];
}

interface OutputRejoinDeps {
  /** Whether this device is an active output in the last state received. */
  isOutput: () => boolean;
  /** Only a signed-in socket may change outputs. */
  canChangeOutputs: () => boolean;
  deviceId: () => string | null;
  send: (action: WsAction) => unknown;
}

/** Remembers that this device was a speaker when the socket dropped and asks
 *  for the role back on the first state of the next connection. A fresh page
 *  load has nothing to remember, so a reload never claims the output. */
export function createOutputRejoin(deps: OutputRejoinDeps): {
  onStatus: (status: WsStatus) => void;
  onMessage: (message: WsMessage) => void;
} {
  let status: WsStatus = "disconnected";
  let wasOutput = false;
  let awaitingFirstState = false;
  return {
    onStatus(next) {
      if (status === "connected" && next !== "connected") wasOutput = deps.isOutput();
      if (next === "connected") awaitingFirstState = true;
      status = next;
    },
    onMessage(message) {
      if (message.type !== "state_snapshot" && message.type !== "state_changed") return;
      if (!awaitingFirstState) return;
      awaitingFirstState = false;
      const rejoin = wasOutput;
      wasOutput = false;
      const deviceId = deps.deviceId();
      if (!rejoin || deviceId === null || !deps.canChangeOutputs()) return;
      const outputs = outputsToRejoin(message.state, deviceId);
      if (outputs !== null) deps.send({ type: "set_active_outputs", device_ids: outputs });
    },
  };
}
