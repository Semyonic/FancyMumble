import { render, screen, waitFor } from "@testing-library/react";
import { beforeEach, describe, expect, it, vi } from "vitest";
import AppVersion from "../elements/AppVersion";
import { TabbedPage } from "../elements/TabbedPage";

const getVersion = vi.hoisted(() => vi.fn());
vi.mock("@tauri-apps/api/app", () => ({ getVersion }));

describe("AppVersion", () => {
  beforeEach(() => {
    getVersion.mockReset();
  });

  it("says which version is running", async () => {
    getVersion.mockResolvedValue("0.3.12");
    render(<AppVersion />);
    expect(await screen.findByText("FancyMumble 0.3.12")).toBeTruthy();
  });

  it("shows nothing when the version is unknown", async () => {
    const error = vi.spyOn(console, "error").mockImplementation(() => {});
    getVersion.mockRejectedValue(new Error("no"));
    const { container } = render(<AppVersion />);
    await waitFor(() => expect(error).toHaveBeenCalled());
    expect(container.textContent).toBe("");
    error.mockRestore();
  });

  it("has a place below the tabs", async () => {
    getVersion.mockResolvedValue("0.3.12");
    render(
      <TabbedPage
        heading="Settings"
        tabs={[{ id: "a", label: "Audio", icon: null }]}
        activeTab="a"
        onTabChange={() => {}}
        onBack={() => {}}
        sidebarFooter={<AppVersion />}
      >
        content
      </TabbedPage>,
    );
    const version = await screen.findByText("FancyMumble 0.3.12");
    expect(version.closest("nav")).not.toBeNull();
  });
});
