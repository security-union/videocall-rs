/**
 * The login page's provider list and the refused-sign-in banner.
 *
 * The page asks meeting-api for `GET /login/providers` and shows one
 * "Continue with X" button per provider; each button is a top-level
 * navigation to meeting-api's `/login?provider=<name>&returnTo=<url>`. A
 * refused sign-in lands on the app's `/login/refused?error=<CODE>&provider=<name>`.
 *
 * The e2e stack runs with OAuth off and no identity provider, so these tests
 * turn `oauthEnabled` on in the served `config.js` (helpers/app-config.ts),
 * answer `/login/providers` themselves, and stop the sign-in navigation at
 * meeting-api's `/login` with a stub page. Nothing reaches a real provider.
 */
import { test, expect, type BrowserContext, type Page, type Route } from "@playwright/test";
import { overrideAppConfig } from "../helpers/app-config";
import { API_URL, UI_URL } from "../helpers/device-auth";
import { waitForServices } from "../helpers/wait-for-services";

interface Provider {
  name: string;
  display_name: string;
  /** Decided by meeting-api from the issuer; only "google" earns the Google mark. */
  kind: "google" | "oidc";
}

const PROVIDERS: Provider[] = [
  { name: "google", display_name: "Google", kind: "google" },
  { name: "okta", display_name: "Acme SSO", kind: "oidc" },
];

/** Generic fallback copy for EMAIL_MISSING when no listed provider is named. */
const EMAIL_MISSING_GENERIC =
  "Your sign-in provider didn't share an email address. Allow it to share your email, or choose another option below.";

/** What the page sends as `returnTo` when nothing else asked for one. */
const DEFAULT_RETURN_TO = `${UI_URL}/`;

const API_ORIGIN = new URL(API_URL).origin;

function isApiPath(url: URL, pathname: string): boolean {
  return url.origin === API_ORIGIN && url.pathname === pathname;
}

/** The page fetches cross-origin with credentials, so the stub needs CORS. */
const CORS_HEADERS = {
  "access-control-allow-origin": new URL(UI_URL).origin,
  "access-control-allow-credentials": "true",
};

function fulfillProviders(route: Route, providers: Provider[]): Promise<void> {
  return route.fulfill({
    status: 200,
    contentType: "application/json",
    headers: CORS_HEADERS,
    body: JSON.stringify({ providers, email_login: false }),
  });
}

/** Count `/login/providers` requests and answer each with `answer`. */
async function routeProviders(
  context: BrowserContext,
  answer: (route: Route) => Promise<void>,
): Promise<{ count: () => number }> {
  let requests = 0;
  await context.route(
    (url) => isApiPath(url, "/login/providers"),
    async (route) => {
      requests += 1;
      await answer(route);
    },
  );
  return { count: () => requests };
}

/**
 * Stop the sign-in navigation at meeting-api's `/login` with a stub page, so
 * the test can read the URL the button built.
 */
async function stubApiLogin(context: BrowserContext): Promise<void> {
  await context.route(
    (url) => isApiPath(url, "/login"),
    (route) =>
      route.fulfill({
        status: 200,
        contentType: "text/html",
        body: "<!doctype html><title>stub login</title><p>stub login</p>",
      }),
  );
}

/** Click `button` and return the meeting-api `/login` URL it navigated to. */
async function signInUrl(page: Page, testId: string): Promise<URL> {
  await page.getByTestId(testId).click();
  await page.waitForURL((url) => isApiPath(url, "/login"));
  return new URL(page.url());
}

test.describe("Login page providers", () => {
  test.beforeAll(async () => {
    await waitForServices();
  });

  test.describe("OAuth on", () => {
    test.beforeEach(async ({ context }) => {
      await overrideAppConfig(context, { oauthEnabled: "true" });
      await stubApiLogin(context);
    });

    test("two listed providers render in order and each starts its own sign-in", async ({
      page,
      context,
    }) => {
      // Hold the first answer so the loading placeholder can be seen.
      let release: () => void = () => {};
      const held = new Promise<void>((resolve) => (release = resolve));
      const providers = await routeProviders(context, async (route) => {
        await held;
        await fulfillProviders(route, PROVIDERS);
      });

      await page.goto("/login");
      await expect(page.locator(".login-subtitle")).toHaveText("Sign in to continue");
      const loading = page.getByTestId("login-providers-loading");
      await expect(loading).toHaveAttribute("role", "status");
      await expect(loading).toContainText("Loading sign-in options");
      // A fresh browser has no remembered count, so one placeholder pill.
      await expect(loading.locator(".login-provider-skeleton")).toHaveCount(1);
      release();

      const list = page.getByTestId("login-providers");
      await expect(list).toBeVisible();
      await expect(page.getByTestId("login-providers-loading")).toHaveCount(0);
      const buttons = list.locator("[data-provider]");
      await expect(buttons).toHaveCount(2);
      await expect(buttons.nth(0)).toHaveAttribute("data-provider", "google");
      await expect(buttons.nth(0)).toHaveAttribute("data-testid", "login-provider-google");
      await expect(buttons.nth(0)).toHaveText("Continue with Google");
      await expect(buttons.nth(0)).toHaveClass(/gsi-material-button/);
      await expect(buttons.nth(1)).toHaveAttribute("data-provider", "okta");
      await expect(buttons.nth(1)).toHaveAttribute("data-testid", "login-provider-okta");
      await expect(buttons.nth(1)).toHaveText("Continue with Acme SSO");
      // Named okta but not displayed as "Okta": no Okta mark.
      await expect(buttons.nth(1)).toHaveClass(/generic-sign-in-button/);
      await expect(page.getByTestId("login-error")).toHaveCount(0);
      await expect(page.getByTestId("login-providers-retry")).toHaveCount(0);
      // The list arrived with the page's URL left as it was.
      expect(page.url()).toBe(`${UI_URL}/login`);

      for (const provider of PROVIDERS) {
        await page.goto("/login");
        const url = await signInUrl(page, `login-provider-${provider.name}`);
        expect(url.searchParams.get("provider")).toBe(provider.name);
        expect(url.searchParams.get("returnTo")).toBe(DEFAULT_RETURN_TO);
        expect([...url.searchParams.keys()].sort()).toEqual(["provider", "returnTo"]);
      }
      // One fetch per mount: the first visit plus one per button.
      expect(providers.count()).toBe(1 + PROVIDERS.length);
    });

    test("the brand mark follows kind and display name, not the provider name", async ({
      page,
      context,
    }) => {
      await routeProviders(context, (route) =>
        fulfillProviders(route, [
          { name: "google", display_name: "Google Workspace SSO", kind: "oidc" },
          { name: "okta", display_name: "Okta", kind: "oidc" },
          { name: "corp", display_name: "Corp Google", kind: "google" },
        ]),
      );

      await page.goto("/login");

      const google = page.getByTestId("login-provider-google");
      await expect(google).toHaveText("Continue with Google Workspace SSO");
      await expect(google).toHaveClass(/generic-sign-in-button/);
      await expect(google).not.toHaveClass(/gsi-material-button/);
      await expect(page.getByTestId("login-provider-okta")).toHaveClass(/okta-sign-in-button/);
      const corp = page.getByTestId("login-provider-corp");
      await expect(corp).toHaveClass(/gsi-material-button/);
      await expect(corp).toHaveAttribute("data-provider", "corp");
    });

    test("a provider list that never answers falls back after the client timeout", async ({
      page,
      context,
    }) => {
      // Never answered: the page gives up on its own (6 s) and falls back.
      await routeProviders(context, () => new Promise<void>(() => {}));

      await page.goto("/login");
      await expect(page.getByTestId("login-providers-loading")).toBeVisible();

      await expect(page.getByTestId("login-provider-google")).toHaveText("Continue with Google", {
        timeout: 15_000,
      });
      await expect(page.getByTestId("login-providers-loading")).toHaveCount(0);
      await expect(page.getByTestId("login-providers-retry")).toHaveCount(0);
    });

    test("a failed provider fetch falls back to the configured provider's button", async ({
      page,
      context,
    }) => {
      await routeProviders(context, (route) => route.abort("failed"));

      await page.goto("/login");

      const buttons = page.getByTestId("login-providers").locator("[data-provider]");
      await expect(buttons).toHaveCount(1);
      // The stack's config.js says oauthProvider "google".
      const google = page.getByTestId("login-provider-google");
      await expect(google).toHaveText("Continue with Google");
      // A configured brand button stands on its own: no retry offered.
      await expect(page.getByTestId("login-providers-retry")).toHaveCount(0);

      // The fallback lets meeting-api pick its default provider.
      const url = await signInUrl(page, "login-provider-google");
      expect(url.searchParams.has("provider")).toBe(false);
      expect(url.searchParams.get("returnTo")).toBe(DEFAULT_RETURN_TO);
    });

    test("with no configured brand, a failed fetch offers a retry that loads the list", async ({
      page,
      context,
    }) => {
      await overrideAppConfig(context, { oauthEnabled: "true", oauthProvider: "" });
      let fail = true;
      let release: () => void = () => {};
      const held = new Promise<void>((resolve) => (release = resolve));
      await routeProviders(context, async (route) => {
        if (fail) return route.abort("failed");
        await held;
        await fulfillProviders(route, PROVIDERS);
      });

      await page.goto("/login");

      await expect(page.getByTestId("login-provider-generic")).toHaveText("Sign in");
      const status = page.getByTestId("login-providers-status");
      await expect(status).toHaveAttribute("aria-live", "polite");
      await expect(status).toContainText("Couldn't load sign-in options.");
      const retry = page.getByTestId("login-providers-retry");
      await expect(retry).toHaveText("Try again");
      await expect(retry).toHaveAttribute("aria-disabled", "false");

      fail = false;
      await retry.click();

      // In flight: the button says so and refuses a second click.
      await expect(retry).toHaveText("Trying again\u2026");
      await expect(retry).toHaveAttribute("aria-disabled", "true");
      release();

      const google = page.getByTestId("login-provider-google");
      await expect(google).toHaveText("Continue with Google");
      // The retry button is gone, so focus moves to the first provider.
      await expect(google).toBeFocused();
      await expect(page.getByTestId("login-provider-okta")).toHaveText("Continue with Acme SSO");
      await expect(page.getByTestId("login-provider-generic")).toHaveCount(0);
      await expect(page.getByTestId("login-providers-retry")).toHaveCount(0);
      await expect(page.getByTestId("login-providers-status")).toHaveCount(0);
    });

    test("an empty provider list shows the configured button without a retry", async ({
      page,
      context,
    }) => {
      await routeProviders(context, (route) => fulfillProviders(route, []));

      await page.goto("/login");

      await expect(page.getByTestId("login-provider-google")).toHaveText("Continue with Google");
      await expect(page.getByTestId("login-providers").locator("[data-provider]")).toHaveCount(1);
      await expect(page.getByTestId("login-providers-retry")).toHaveCount(0);
    });

    test("a refused sign-in names the listed provider in the banner", async ({ page, context }) => {
      await routeProviders(context, (route) => fulfillProviders(route, PROVIDERS));

      await page.goto("/login/refused?error=EMAIL_NOT_VERIFIED&provider=okta");

      const banner = page.getByRole("alert");
      await expect(banner).toHaveAttribute("data-testid", "login-error");
      await expect(banner).toHaveText(
        "Acme SSO hasn't verified your email address. Verify it with Acme SSO, then try again.",
      );
      // The banner sits above the usual buttons, which still work.
      await expect(page.getByTestId("login-provider-okta")).toBeVisible();
      await expect(page).toHaveURL(
        `${UI_URL}/login/refused?error=EMAIL_NOT_VERIFIED&provider=okta`,
      );

      // The other codes, each with its own copy.
      const copies: [string, string][] = [
        [
          "EMAIL_MISSING",
          "Acme SSO didn't share an email address. Allow Acme SSO to share your email, or choose another option below.",
        ],
        [
          "EMAIL_INVALID",
          "That email address can't be used here. Choose another sign-in option below.",
        ],
        [
          "ACCOUNT_EXISTS_UNLINKED",
          "An account with this email already exists. Sign in with the option you used before.",
        ],
        ["USERINFO_SUBJECT_MISMATCH", "Sign-in failed. Please try again."],
      ];
      for (const [code, copy] of copies) {
        await page.goto(`/login/refused?error=${code}&provider=okta`);
        await expect(page.getByTestId("login-error")).toHaveText(copy);
      }

      // Signing in again forwards neither `error` nor the refused provider.
      const url = await signInUrl(page, "login-provider-google");
      expect(url.searchParams.get("provider")).toBe("google");
      expect(url.searchParams.get("returnTo")).toBe(DEFAULT_RETURN_TO);
      expect(url.searchParams.has("error")).toBe(false);
    });

    test("an unknown refusal code or no params shows the plain login page", async ({
      page,
      context,
    }) => {
      await routeProviders(context, (route) => fulfillProviders(route, PROVIDERS));

      for (const path of ["/login/refused?error=SOMETHING_ELSE&provider=okta", "/login/refused"]) {
        await page.goto(path);
        await expect(page.getByTestId("login-provider-okta")).toBeVisible();
        await expect(page.getByTestId("login-error")).toHaveCount(0);
        await expect(page.getByText("SOMETHING_ELSE")).toHaveCount(0);
      }
    });

    test("markup in the refused URL is never rendered", async ({ page, context }) => {
      await routeProviders(context, (route) => fulfillProviders(route, PROVIDERS));
      const injected = "<img src=x onerror=window.__loginInjected=1>";
      const visible = /onerror|__loginInjected|<img/;

      // As the code: not a known refusal, so no banner at all.
      await page.goto(
        `/login/refused?error=${encodeURIComponent(injected)}&provider=${encodeURIComponent(injected)}`,
      );
      await expect(page.getByTestId("login-provider-google")).toBeVisible();
      await expect(page.getByTestId("login-error")).toHaveCount(0);
      await expect(page.locator("body")).not.toContainText(visible);
      await expect(page.locator('img[src="x"]')).toHaveCount(0);

      // As the provider with a real code: the banner stays generic, because
      // the name only ever picks a listed display name.
      await page.goto(
        `/login/refused?error=EMAIL_MISSING&provider=${encodeURIComponent(injected)}`,
      );
      await expect(page.getByTestId("login-error")).toHaveText(EMAIL_MISSING_GENERIC);
      await expect(page.locator("body")).not.toContainText(visible);
      await expect(page.locator('img[src="x"]')).toHaveCount(0);

      const ran = await page.evaluate(
        () => (window as unknown as { __loginInjected?: number }).__loginInjected,
      );
      expect(ran).toBeUndefined();
    });
  });

  test.describe("OAuth off (the stack's default)", () => {
    test("no provider request is made and the configured button shows", async ({
      page,
      context,
    }) => {
      const providers = await routeProviders(context, (route) =>
        fulfillProviders(route, PROVIDERS),
      );

      await page.goto("/login");

      await expect(page.getByTestId("login-provider-google")).toHaveText("Continue with Google");
      await expect(page.getByTestId("login-providers").locator("[data-provider]")).toHaveCount(1);
      await expect(page.getByTestId("login-providers-retry")).toHaveCount(0);
      expect(page.url()).toBe(`${UI_URL}/login`);
      expect(providers.count()).toBe(0);
    });

    test("a refused sign-in still shows a generic banner", async ({ page }) => {
      await page.goto("/login/refused?error=EMAIL_MISSING&provider=google");

      await expect(page.getByTestId("login-error")).toHaveText(EMAIL_MISSING_GENERIC);
      await expect(page.getByTestId("login-provider-google")).toBeVisible();
    });
  });
});
