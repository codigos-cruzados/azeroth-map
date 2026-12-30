import { render } from "svelte/server";
import { describe, expect, it } from "vitest";
import SegmentedControl from "./SegmentedControl.svelte";

describe("SegmentedControl", () => {
  it("renders all options with distinct aria-pressed state and active styling", () => {
    const { body } = render(SegmentedControl, {
      props: {
        ariaLabel: "UI mode",
        testId: "mode-group",
        value: "power",
        onValueChange: () => {},
        options: [
          { value: "simple", label: "Simple", testId: "opt-simple" },
          {
            value: "power",
            label: "Power",
            testId: "opt-power",
            activeClass: "bg-power-accent font-semibold text-power-foreground",
          },
        ],
      },
    });

    expect(body).toContain('data-testid="mode-group"');
    expect(body).toContain('aria-label="UI mode"');
    expect(body).toContain('data-testid="opt-simple"');
    expect(body).toContain('aria-pressed="false"');
    expect(body).toContain('data-testid="opt-power"');
    expect(body).toContain('aria-pressed="true"');
    expect(body).toContain("bg-power-accent");
  });

  it("renders optional dot indicators and full-width grid tracks", () => {
    const { body } = render(SegmentedControl, {
      props: {
        ariaLabel: "Faction",
        value: "horde",
        fullWidth: true,
        size: "md",
        onValueChange: () => {},
        options: [
          { value: "alliance", label: "Alliance", dotClass: "bg-faction-alliance" },
          { value: "horde", label: "Horde", dotClass: "bg-faction-horde" },
        ],
      },
    });

    expect(body).toContain("grid-template-columns: repeat(2, minmax(0, 1fr))");
    expect(body).toContain("bg-faction-alliance");
    expect(body).toContain("bg-faction-horde");
  });
});
