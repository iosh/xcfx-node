import { createNode } from "@xcfx/node";
import { expect, test } from "vitest";

test("advances the Core Space epoch after mining from eSpace", async () => {
  const node = await createNode({ mining: { mode: "manual" } });

  try {
    const epoch = await node.core.request({ method: "cfx_epochNumber" });
    expect(epoch).toBe("0x0");

    const block = await node.espace.request({ method: "eth_blockNumber" });
    expect(block).toBe("0x0");

    await node.espace.request({ method: "xcfx_mine" });

    const minedEpoch = await node.core.request({ method: "cfx_epochNumber" });
    expect(minedEpoch).toBe("0x1");
  } finally {
    await node.close();
  }
});
