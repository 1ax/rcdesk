import { describe, expect, it } from "vitest";
import type { SignalMessage } from "./generated/SignalMessage";
import { signalErrorLabel } from "./app";
import { AD_SIGNED_OUT_NOTICE, adBarText, adErrorLabel, createAdLogin } from "./adLogin";

// Node test environment (no DOM): fake elements with the properties adLogin touches.
type Listener = (event: { preventDefault(): void }) => void;
class FakeEl {
  hidden = false;
  disabled = false;
  value = "";
  textContent: string | null = "";
  listeners = new Map<string, Listener>();
  addEventListener(type: string, listener: Listener): void {
    this.listeners.set(type, listener);
  }
  fire(type: string): { prevented: boolean } {
    const state = { prevented: false };
    this.listeners.get(type)?.({
      preventDefault: () => {
        state.prevented = true;
      },
    });
    return state;
  }
}

const IDS = [
  "#pin-panel",
  "#ad-empty",
  "#ad-login",
  "#ad-login-form",
  "#ad-login-user",
  "#ad-login-password",
  "#ad-login-submit",
  "#ad-login-status",
  "#ad-bar",
  "#ad-bar-name",
  "#ad-sign-out-btn",
] as const;

function setup(opts: { connectionLost?: boolean } = {}) {
  const els = Object.fromEntries(IDS.map((id) => [id, new FakeEl()])) as Record<
    (typeof IDS)[number],
    FakeEl
  >;
  const sent: SignalMessage[] = [];
  const ad = createAdLogin({
    send: (msg) => sent.push(msg),
    root: { querySelector: (selector) => els[selector as (typeof IDS)[number]] },
    isConnectionLost: () => opts.connectionLost === true,
    fallbackLabel: signalErrorLabel,
  });
  return { els, sent, ad };
}

type Auth = Extract<SignalMessage, { type: "authenticated" }>;
const auth = (over: Partial<Auth>): Auth => ({
  type: "authenticated",
  token: null,
  devices: [],
  lan_hub: false,
  ad_login: false,
  ad_user: null,
  ...over,
});

function fill(els: ReturnType<typeof setup>["els"], login: string, password: string): void {
  els["#ad-login-user"].value = login;
  els["#ad-login-password"].value = password;
}

describe("AD login screen", () => {
  it("shows the form, hides the PIN panel and the signed-in bar without a token", () => {
    const { els, ad } = setup();
    ad.onAuthenticated(auth({ ad_login: true }));
    expect(ad.isAdMode()).toBe(true);
    expect(els["#ad-login"].hidden).toBe(false);
    expect(els["#ad-bar"].hidden).toBe(true);
    expect(els["#pin-panel"].hidden).toBe(true);
  });

  it("keeps the regular screen when ad_login is false", () => {
    const { els, ad } = setup();
    ad.onAuthenticated(auth({ ad_login: false }));
    expect(ad.isAdMode()).toBe(false);
    expect(els["#ad-login"].hidden).toBe(true);
    expect(els["#ad-bar"].hidden).toBe(true);
    expect(els["#pin-panel"].hidden).toBe(false);
    ad.onAuthenticated(auth({ ad_login: false, token: "t" }));
    expect(els["#ad-bar"].hidden).toBe(true);
    expect(els["#pin-panel"].hidden).toBe(false);
  });

  it("sends ad_login on submit, locks the button, clears the password after an error", () => {
    const { els, sent, ad } = setup();
    ad.onAuthenticated(auth({ ad_login: true }));
    fill(els, " support1 ", "Secret-1");
    const ev = els["#ad-login-form"].fire("submit");
    expect(ev.prevented).toBe(true);
    expect(sent).toEqual([{ type: "ad_login", login: "support1", password: "Secret-1" }]);
    expect(els["#ad-login-submit"].disabled).toBe(true);
    // A second submit while pending sends nothing.
    els["#ad-login-form"].fire("submit");
    expect(sent).toHaveLength(1);

    expect(ad.onError("wrong login or password, or no access")).toBe(true);
    expect(els["#ad-login-password"].value).toBe("");
    expect(els["#ad-login-submit"].disabled).toBe(false);
    expect(els["#ad-login-status"].textContent).toBe(
      "Неверный логин или пароль, либо нет доступа к rcdesk",
    );
  });

  it("does not send an empty login or password", () => {
    const { els, sent, ad } = setup();
    ad.onAuthenticated(auth({ ad_login: true }));
    fill(els, "support1", "");
    els["#ad-login-form"].fire("submit");
    expect(sent).toEqual([]);
    expect(els["#ad-login-status"].textContent).toBe("Введите логин и пароль");
  });

  it("does not send while the connection is lost", () => {
    const { els, sent, ad } = setup({ connectionLost: true });
    ad.onAuthenticated(auth({ ad_login: true }));
    fill(els, "u", "p");
    els["#ad-login-form"].fire("submit");
    expect(sent).toEqual([]);
    expect(els["#ad-login-submit"].disabled).toBe(false);
  });

  it("shows the list header with the name, hides the form, clears the password on success", () => {
    const { els, ad } = setup();
    ad.onAuthenticated(auth({ ad_login: true }));
    fill(els, "support1", "Secret-1");
    els["#ad-login-form"].fire("submit");
    ad.onAuthenticated(auth({ ad_login: true, token: "tok", ad_user: "Иван Петров" }));
    expect(els["#ad-login-password"].value).toBe("");
    expect(els["#ad-login"].hidden).toBe(true);
    expect(els["#ad-bar"].hidden).toBe(false);
    expect(els["#ad-bar-name"].textContent).toBe("Вы вошли как Иван Петров");
    expect(els["#pin-panel"].hidden).toBe(true);
    expect(els["#ad-login-submit"].disabled).toBe(false);
  });

  it("hides only the PIN panel: the rest of the side column (download, help link) stays", () => {
    const { els, ad } = setup();
    ad.onAuthenticated(auth({ ad_login: true, token: "tok", ad_user: "x" }));
    expect(els["#pin-panel"].hidden).toBe(true);
    // The side column itself is not touched by the controller.
    expect(Object.keys(els)).not.toContain(".home-side");
  });

  it("shows the empty-list hint only while signed in with no devices", () => {
    const { els, ad } = setup();
    ad.onAuthenticated(auth({ ad_login: true }));
    expect(els["#ad-empty"].hidden).toBe(true);
    ad.onAuthenticated(auth({ ad_login: true, token: "tok", ad_user: "x" }));
    expect(els["#ad-empty"].hidden).toBe(false);
    ad.onDevices(2);
    expect(els["#ad-empty"].hidden).toBe(true);
    ad.onDevices(0);
    expect(els["#ad-empty"].hidden).toBe(false);
    ad.onSignedOut();
    expect(els["#ad-empty"].hidden).toBe(true);
  });

  it("outside AD mode neither the PIN panel nor the hint changes", () => {
    const { els, ad } = setup();
    ad.onAuthenticated(auth({ ad_login: false, token: "t" }));
    expect(els["#pin-panel"].hidden).toBe(false);
    expect(els["#ad-empty"].hidden).toBe(true);
  });

  it("the sign-out button sends sign_out", () => {
    const { els, sent, ad } = setup();
    ad.onAuthenticated(auth({ ad_login: true, token: "tok", ad_user: "x" }));
    els["#ad-sign-out-btn"].fire("click");
    expect(sent).toEqual([{ type: "sign_out" }]);
  });

  it("signed_out in AD mode returns to the form with a notice; a later login clears it", () => {
    const { els, ad } = setup();
    ad.onAuthenticated(auth({ ad_login: true, token: "tok", ad_user: "x" }));
    ad.onSignedOut();
    expect(els["#ad-login"].hidden).toBe(false);
    expect(els["#ad-bar"].hidden).toBe(true);
    expect(els["#ad-login-status"].textContent).toBe(AD_SIGNED_OUT_NOTICE);
    // The anonymous `authenticated` that follows keeps the notice.
    ad.onAuthenticated(auth({ ad_login: true }));
    expect(els["#ad-login-status"].textContent).toBe("Сеанс входа завершён");
    fill(els, "u", "p");
    els["#ad-login-form"].fire("submit");
    expect(els["#ad-login-status"].textContent).toBe("");
  });

  it("signed_out outside AD mode changes nothing", () => {
    const { els, ad } = setup();
    ad.onAuthenticated(auth({ ad_login: false }));
    ad.onSignedOut();
    expect(els["#ad-login-status"].textContent).toBe("");
    expect(els["#ad-login"].hidden).toBe(true);
  });

  it("an error with no login pending is not consumed", () => {
    const { ad } = setup();
    ad.onAuthenticated(auth({ ad_login: true }));
    expect(ad.onError("internal error")).toBe(false);
  });

  it("a closed socket drops the pending request and the password", () => {
    const { els, ad } = setup();
    ad.onAuthenticated(auth({ ad_login: true }));
    fill(els, "u", "p");
    els["#ad-login-form"].fire("submit");
    ad.onConnectionClosed();
    expect(els["#ad-login-password"].value).toBe("");
    expect(els["#ad-login-submit"].disabled).toBe(false);
  });
});

describe("AD texts", () => {
  it("translates the server errors", () => {
    expect(adErrorLabel("wrong login or password, or no access", signalErrorLabel)).toBe(
      "Неверный логин или пароль, либо нет доступа к rcdesk",
    );
    expect(adErrorLabel("domain controller unavailable", signalErrorLabel)).toBe(
      "Контроллер домена недоступен, попробуйте позже",
    );
    expect(adErrorLabel("too many attempts", signalErrorLabel)).toBe(
      "Слишком много попыток — подождите и попробуйте снова",
    );
    expect(adErrorLabel("disabled in domain mode", signalErrorLabel)).toBe(
      "Недоступно на сервере с входом через домен",
    );
    expect(adErrorLabel("internal error", signalErrorLabel)).toBe(signalErrorLabel("internal error"));
  });

  it("the generic translator knows the domain errors, `too many attempts` stays about PIN", () => {
    expect(signalErrorLabel("disabled in domain mode")).toBe("Недоступно на сервере с входом через домен");
    expect(signalErrorLabel("too many attempts")).toContain("PIN");
  });

  it("formats the bar text", () => {
    expect(adBarText("Иван Петров")).toBe("Вы вошли как Иван Петров");
    expect(adBarText(null)).toBe("Вы вошли");
  });
});
