import { test, expect, chromium, Browser } from "@playwright/test";
import { waitForServices } from "../helpers/wait-for-services";
import {
  BROWSER_ARGS,
  createAuthenticatedContext,
  joinMeetingFromPage,
  navigateToMeeting,
  startTwoPartyMeeting,
} from "../helpers/meeting";

// Display names may be written in any script. The server validates and
// normalizes them; every participant sees the name as typed.

const HOST_NAME = "José";
const GUEST_NAME = "李明";

test.describe("Unicode display names", () => {
  test.beforeAll(async () => {
    await waitForServices();
  });

  test("participants with non-ASCII names see each other's names", async ({ baseURL }) => {
    const uiURL = baseURL || "http://localhost:80";
    const meetingId = `e2e_unicode_${Date.now()}`;
    const browsers: Browser[] = [
      await chromium.launch({ args: BROWSER_ARGS }),
      await chromium.launch({ args: BROWSER_ARGS }),
    ];
    try {
      const hostCtx = await createAuthenticatedContext(
        browsers[0],
        "unicode-host@videocall.rs",
        HOST_NAME,
        uiURL,
      );
      const guestCtx = await createAuthenticatedContext(
        browsers[1],
        "unicode-guest@videocall.rs",
        GUEST_NAME,
        uiURL,
      );
      const hostPage = await hostCtx.newPage();
      const guestPage = await guestCtx.newPage();

      await startTwoPartyMeeting(hostPage, HOST_NAME, guestPage, GUEST_NAME, meetingId);

      // Each side shows the other's name on the tile, with text-direction
      // isolation on the name and the user id as the tooltip.
      const guestOnHost = hostPage
        .locator("#grid-container .floating-name", { hasText: GUEST_NAME })
        .first();
      await expect(guestOnHost).toBeVisible({ timeout: 30_000 });
      await expect(guestOnHost).toHaveAttribute("title", "unicode-guest@videocall.rs");
      await expect(guestOnHost.locator(".floating-name-text")).toHaveText(GUEST_NAME);
      await expect(guestOnHost.locator(".floating-name-text")).toHaveAttribute("dir", "auto");

      const hostOnGuest = guestPage
        .locator("#grid-container .floating-name", { hasText: HOST_NAME })
        .first();
      await expect(hostOnGuest).toBeVisible({ timeout: 30_000 });
      await expect(hostOnGuest.locator(".floating-name-text")).toHaveText(HOST_NAME);

      // The saved name is the normalized one the user typed.
      expect(await guestPage.evaluate(() => localStorage.getItem("vc_display_name"))).toBe(
        GUEST_NAME,
      );
    } finally {
      for (const browser of browsers) {
        await browser.close();
      }
    }
  });

  test("a guest whose name looks like the host's is asked for another name", async ({
    baseURL,
  }) => {
    const uiURL = baseURL || "http://localhost:80";
    const meetingId = `e2e_lookalike_${Date.now()}`;
    const browsers: Browser[] = [
      await chromium.launch({ args: BROWSER_ARGS }),
      await chromium.launch({ args: BROWSER_ARGS }),
    ];
    try {
      const hostCtx = await createAuthenticatedContext(
        browsers[0],
        "lookalike-host@videocall.rs",
        "Mara Lind",
        uiURL,
      );
      const guestCtx = await createAuthenticatedContext(
        browsers[1],
        "lookalike-guest@videocall.rs",
        "Guest",
        uiURL,
      );
      const hostPage = await hostCtx.newPage();
      const guestPage = await guestCtx.newPage();

      await navigateToMeeting(hostPage, meetingId, "Mara Lind");
      expect(await joinMeetingFromPage(hostPage)).toBe("in-meeting");

      // Same letters in capitals: the server refuses it in this meeting.
      await navigateToMeeting(guestPage, meetingId, "MARA LIND");
      const notice = guestPage.getByTestId("display-name-notice");
      await expect(notice).toBeVisible({ timeout: 20_000 });
      await expect(notice).toContainText("looks too much like the host's name");

      // The name stays in the field to edit, and stays saved for other
      // meetings.
      await expect(guestPage.getByTestId("display-name-input")).toHaveValue("MARA LIND");
      expect(await guestPage.evaluate(() => localStorage.getItem("vc_display_name"))).toBe(
        "MARA LIND",
      );

      // A different name gets through.
      const input = guestPage.getByTestId("display-name-input");
      await input.fill("");
      await input.pressSequentially("Mara L Guest", { delay: 30 });
      await input.press("Enter");
      await expect(guestPage.getByText("Enter your display name")).toHaveCount(0, {
        timeout: 20_000,
      });
      expect(["waiting", "in-meeting"]).toContain(await joinMeetingFromPage(guestPage));
    } finally {
      for (const browser of browsers) {
        await browser.close();
      }
    }
  });
});
