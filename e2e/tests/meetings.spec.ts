import { test, expect } from "@playwright/test";
import { injectSessionCookie } from "../helpers/auth";
import { waitForServices } from "../helpers/wait-for-services";

test.describe("Meetings", () => {
  test.beforeAll(async () => {
    await waitForServices();
  });

  test.beforeEach(async ({ context, baseURL }) => {
    await injectSessionCookie(context, { baseURL });
  });

  test("home page loads with meeting form", async ({ page }) => {
    await page.goto("/");
    await page.waitForTimeout(1500);
    await expect(page.locator("h1")).toContainText("videocall.rs");
    await expect(page.locator("#username")).toBeVisible();
    await expect(page.locator("#meeting-id")).toBeVisible();
    await expect(page.getByText("Create a New Meeting ID")).toBeVisible();
    await page.waitForTimeout(1500);
  });

  test("display name input starts empty in a fresh session", async ({ page }) => {
    // In a fresh browser context (no localStorage), the controlled display
    // name input should start with an empty value.
    await page.goto("/");
    await page.waitForTimeout(1500);
    await expect(page.locator("#username")).toHaveValue("");
  });

  test("can join a meeting by filling the form", async ({ page }) => {
    await page.goto("/");
    await page.waitForTimeout(1500);
    // Fill meeting-id first (has oninput handler that triggers re-render),
    // then username last so re-render doesn't clobber it.
    await page.locator("#meeting-id").click();
    await page.locator("#meeting-id").pressSequentially("e2e_test_room", { delay: 80 });
    await page.waitForTimeout(1000);
    await expect(page.getByText("Start or Join Meeting")).toBeVisible();
    // The display name is a controlled input (value bound to signal).
    // Clear it first in case any pre-fill occurred, then type our value.
    await page.locator("#username").click();
    await page.locator("#username").fill("");
    await page.locator("#username").pressSequentially("e2euser", { delay: 80 });
    await page.waitForTimeout(1000);
    // Submit via Enter on the form to avoid re-render race
    await page.locator("#username").press("Enter");
    await expect(page).toHaveURL(/\/meeting\/e2e_test_room/, { timeout: 10_000 });
    await page.waitForTimeout(2000);
  });

  test("create new meeting generates ID and navigates", async ({ page }) => {
    await page.goto("/");
    await page.waitForTimeout(1500);
    // Clear the controlled input before typing to handle any pre-fill
    await page.locator("#username").click();
    await page.locator("#username").fill("");
    await page.locator("#username").pressSequentially("e2euser", { delay: 80 });
    await page.waitForTimeout(1000);
    await page.getByText("Create a New Meeting ID").click();
    await expect(page).toHaveURL(/\/meeting\/[a-f0-9]+/, { timeout: 10_000 });
    await page.waitForTimeout(2000);
  });

  test("display name is saved to localStorage on form submit", async ({ page }) => {
    // The display name should be saved to localStorage when "Start or Join
    // Meeting" is clicked (not on keystroke). Verify by joining, then
    // navigating back to the home page and checking the input is pre-filled.
    const meetingId = `e2e_persist_${Date.now()}`;
    await page.goto("/");
    await page.waitForTimeout(1500);

    await page.locator("#meeting-id").click();
    await page.locator("#meeting-id").pressSequentially(meetingId, { delay: 80 });
    await page.locator("#username").click();
    await page.locator("#username").fill("");
    await page.locator("#username").pressSequentially("PersistUser", { delay: 80 });
    await page.waitForTimeout(500);
    await page.locator("#username").press("Enter");
    await expect(page).toHaveURL(new RegExp(`/meeting/${meetingId}`), { timeout: 10_000 });

    // Navigate back to home page
    await page.goto("/");
    await page.waitForTimeout(2000);

    // The display name input should be pre-filled from localStorage
    await expect(page.locator("#username")).toHaveValue("PersistUser", { timeout: 5_000 });
  });

  test("navigating directly to a meeting URL without a display name shows inline prompt", async ({
    page,
  }) => {
    // When no display name is stored, the meeting page shows an inline
    // display name prompt instead of redirecting to the home page.
    await page.goto("/meeting/no_username_test");
    await page.waitForTimeout(2000);
    // Should stay on the meeting page, NOT redirect to "/"
    await expect(page).toHaveURL(/\/meeting\/no_username_test/);
    // The inline prompt should be visible with input and join button
    await expect(page.getByText("Enter your display name")).toBeVisible({ timeout: 5_000 });
    await expect(page.getByTestId("display-name-input")).toBeVisible({ timeout: 5_000 });
    await expect(page.getByText("Join Meeting")).toBeVisible({ timeout: 5_000 });
  });

  test("an invalid saved display name is discarded and the prompt appears", async ({ page }) => {
    // A saved name that fails the display-name rule must not auto-join (the
    // server would answer 400 INVALID_DISPLAY_NAME). It is dropped on load.
    await page.addInitScript(() => localStorage.setItem("vc_display_name", "bad<name>"));
    await page.goto("/meeting/invalid_saved_name_test");
    await expect(page.getByText("Enter your display name")).toBeVisible({ timeout: 10_000 });
    await expect(page.getByTestId("display-name-input")).toHaveValue("");
    // addInitScript runs again on every load, so the prompt itself is the
    // proof that the app did not join with the saved name.
    await expect(page).toHaveURL(/\/meeting\/invalid_saved_name_test/);
  });

  test("a name in another script is accepted on the home page", async ({ page }) => {
    await page.goto("/");
    await page.waitForTimeout(1500);
    await page.locator("#username").click();
    await page.locator("#username").fill("");
    await page.locator("#username").pressSequentially("Олена", { delay: 80 });
    await page.waitForTimeout(500);
    await page.getByText("Create a New Meeting ID").click();
    await expect(page).toHaveURL(/\/meeting\/[a-f0-9]+/, { timeout: 10_000 });
    expect(await page.evaluate(() => localStorage.getItem("vc_display_name"))).toBe("Олена");
  });

  test("a name with a disallowed character shows the validation message", async ({ page }) => {
    await page.goto("/");
    await page.waitForTimeout(1500);
    await page.locator("#username").click();
    await page.locator("#username").fill("");
    await page.locator("#username").pressSequentially("bad<name>", { delay: 80 });
    await page.waitForTimeout(500);
    await page.getByText("Create a New Meeting ID").click();
    // The message names the refused character by code point.
    await expect(page.locator(".field-error")).toContainText("U+003C", { timeout: 5_000 });
    await expect(page).toHaveURL(/\/$/);
  });

  test("the meeting page name prompt shows the validation message", async ({ page }) => {
    await page.goto("/meeting/prompt_validation_test");
    const input = page.getByTestId("display-name-input");
    await expect(input).toBeVisible({ timeout: 10_000 });
    await input.pressSequentially("Ana!", { delay: 80 });
    await input.press("Enter");
    await expect(page.getByTestId("display-name-notice")).toContainText("U+0021", {
      timeout: 5_000,
    });
    await expect(page.getByText("Enter your display name")).toBeVisible();
  });

  test("display name is saved to localStorage on create new meeting", async ({ page }) => {
    // Same persistence check, but using the "Create a New Meeting ID" button.
    await page.goto("/");
    await page.waitForTimeout(1500);

    await page.locator("#username").click();
    await page.locator("#username").fill("");
    await page.locator("#username").pressSequentially("CreateUser", { delay: 80 });
    await page.waitForTimeout(500);
    await page.getByText("Create a New Meeting ID").click();
    await expect(page).toHaveURL(/\/meeting\/[a-f0-9]+/, { timeout: 10_000 });

    // Navigate back to home page
    await page.goto("/");
    await page.waitForTimeout(2000);

    // The display name input should be pre-filled from localStorage
    await expect(page.locator("#username")).toHaveValue("CreateUser", { timeout: 5_000 });
  });
});
