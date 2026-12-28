import { fireEvent, render, screen } from "@testing-library/react";
import { beforeEach, describe, expect, it, vi } from "vitest";
import { UpdateCheck } from "../../pages/settings/UpdateCheck";

const invoke = vi.hoisted(() => vi.fn());
vi.mock("@tauri-apps/api/core", () => ({ invoke }));

const checkNow = () => {
  render(<UpdateCheck />);
  fireEvent.click(screen.getByRole("button", { name: "Check for updates" }));
};

describe("UpdateCheck", () => {
  beforeEach(() => {
    invoke.mockReset();
  });

  it("says so when there is nothing newer", async () => {
    invoke.mockResolvedValue(null);
    checkNow();
    expect(await screen.findByText("You have the latest version.")).toBeTruthy();
    expect(invoke).toHaveBeenCalledExactlyOnceWith("updater_check_now");
  });

  it("names the new version", async () => {
    invoke.mockResolvedValue("0.4.0");
    checkNow();
    expect(await screen.findByText("Version 0.4.0 is available.")).toBeTruthy();
  });

  it("cannot be started twice at the same time", () => {
    invoke.mockReturnValue(new Promise(() => {}));
    checkNow();
    expect(screen.getByText("Checking...")).toBeTruthy();
    expect(screen.getByRole<HTMLButtonElement>("button").disabled).toBe(true);
  });

  it("admits a failure and can be tried again", async () => {
    const error = vi.spyOn(console, "error").mockImplementation(() => {});
    invoke.mockRejectedValue("no answer in time");
    checkNow();
    expect(await screen.findByText(/Could not check for updates/)).toBeTruthy();
    expect(screen.getByRole<HTMLButtonElement>("button").disabled).toBe(false);
    error.mockRestore();
  });
});
