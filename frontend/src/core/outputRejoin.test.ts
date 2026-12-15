import { describe, expect, it, vi } from "vitest";

import { createOutputRejoin, outputsToRejoin } from "./outputRejoin";
import type { PlayerState, WsMessage } from "./types";

function snapshot(active: string[], multiple = false): WsMessage {
  return {
    type: "state_snapshot",
    your_device_id: "",
    state: { active_output_device_ids: active, multiple_outputs: multiple } as PlayerState,
  };
}

describe("outputsToRejoin", () => {
  it("rejoins an empty room and a multi-output room", () => {
    expect(outputsToRejoin({ active_output_device_ids: [], multiple_outputs: false }, "me"))
      .toEqual(["me"]);
    expect(outputsToRejoin({ active_output_device_ids: ["tv"], multiple_outputs: true }, "me"))
      .toEqual(["tv", "me"]);
  });

  it("leaves a room it is already in, or one another speaker took over", () => {
    expect(outputsToRejoin({ active_output_device_ids: ["me"], multiple_outputs: false }, "me"))
      .toBeNull();
    expect(outputsToRejoin({ active_output_device_ids: ["tv"], multiple_outputs: false }, "me"))
      .toBeNull();
  });
});

describe("createOutputRejoin", () => {
  function setup(options: { output: boolean; signedIn?: boolean }) {
    const send = vi.fn();
    const rejoin = createOutputRejoin({
      isOutput: () => options.output,
      canChangeOutputs: () => options.signedIn ?? true,
      deviceId: () => "me",
      send,
    });
    return { rejoin, send };
  }

  it("asks for the role back once, on the first state after a dropped connection", () => {
    const { rejoin, send } = setup({ output: true });
    rejoin.onStatus("connected");
    rejoin.onMessage(snapshot(["me"]));
    rejoin.onStatus("disconnected");
    rejoin.onStatus("connecting");
    rejoin.onStatus("disconnected");
    rejoin.onStatus("connected");
    rejoin.onMessage(snapshot([]));
    rejoin.onMessage(snapshot([]));

    expect(send).toHaveBeenCalledTimes(1);
    expect(send).toHaveBeenCalledWith({ type: "set_active_outputs", device_ids: ["me"] });
  });

  it("does not claim the output on a first connection, when it was off, or as a guest", () => {
    const fresh = setup({ output: true });
    fresh.rejoin.onStatus("connected");
    fresh.rejoin.onMessage(snapshot([]));
    expect(fresh.send).not.toHaveBeenCalled();

    const off = setup({ output: false });
    off.rejoin.onStatus("connected");
    off.rejoin.onStatus("disconnected");
    off.rejoin.onStatus("connected");
    off.rejoin.onMessage(snapshot([]));
    expect(off.send).not.toHaveBeenCalled();

    const guest = setup({ output: true, signedIn: false });
    guest.rejoin.onStatus("connected");
    guest.rejoin.onStatus("disconnected");
    guest.rejoin.onStatus("connected");
    guest.rejoin.onMessage(snapshot([]));
    expect(guest.send).not.toHaveBeenCalled();
  });
});
