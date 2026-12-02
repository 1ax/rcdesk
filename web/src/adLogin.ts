/**
 * AD-режим (слайс AD, AD-3, D94): сервер объявляет его в
 * `Authenticated.ad_login`. Владелец становится доменной учёткой техподдержки:
 * без токена -- форма «Вход для техподдержки», с токеном -- «Вы вошли как …» и
 * «Выйти» над общим списком ПК. PIN, аккаунт и ручные устройства скрыты.
 * Пароль живёт только в поле формы: стирается после ответа сервера и нигде не
 * сохраняется.
 */
import type { SignalMessage } from "./generated/SignalMessage";

/** Тексты ошибок сервера, точное совпадение (коды английские, см. `ws.rs`). */
export const AD_ERROR_LABELS: Record<string, string> = {
  "wrong login or password, or no access": "Неверный логин или пароль, либо нет доступа к rcdesk",
  "domain controller unavailable": "Контроллер домена недоступен, попробуйте позже",
  "disabled in domain mode": "Недоступно на сервере с входом через домен",
  "domain login is disabled": "Вход через домен на этом сервере выключен",
};

/** Только для формы входа: общий перевод `too many attempts` говорит про PIN. */
const AD_FORM_ONLY_LABELS: Record<string, string> = {
  "too many attempts": "Слишком много попыток — подождите и попробуйте снова",
};

/** Текст ошибки для формы входа; незнакомый код -- через `fallback`. */
export function adErrorLabel(message: string, fallback: (message: string) => string): string {
  return AD_FORM_ONLY_LABELS[message] ?? AD_ERROR_LABELS[message] ?? fallback(message);
}

export const AD_SIGNED_OUT_NOTICE = "Сеанс входа завершён";

/** Строка «Вы вошли как …» (имени нет -- без него). */
export function adBarText(adUser: string | null | undefined): string {
  return adUser ? `Вы вошли как ${adUser}` : "Вы вошли";
}

/** Минимальный набор свойств элементов, чтобы тесты шли без DOM. */
interface El {
  hidden: boolean;
  textContent: string | null;
  addEventListener(type: string, listener: (event: { preventDefault(): void }) => void): void;
}
interface InputEl extends El {
  value: string;
  disabled: boolean;
}
interface ButtonEl extends El {
  disabled: boolean;
}

export interface AdLoginDeps {
  send: (msg: SignalMessage) => void;
  root: { querySelector(selector: string): unknown };
  /** Сокет сигналинга закрыт. */
  isConnectionLost: () => boolean;
  /** Перевод кода ошибки, не относящегося к входу. */
  fallbackLabel: (message: string) => string;
}

type Authenticated = Extract<SignalMessage, { type: "authenticated" }>;

export interface AdLogin {
  /** `authenticated`: обновляет режим, имя и вид экрана; пароль стирается. */
  onAuthenticated: (msg: Authenticated) => void;
  /** Ошибка сервера на запрос входа: показывает её у формы; true -- поглощена. */
  onError: (message: string) => boolean;
  /** `signed_out` или отозванный токен: форма и пояснение (только в AD-режиме). */
  onSignedOut: () => void;
  /** Сокет закрылся: запрос снят, пароль стёрт. */
  onConnectionClosed: () => void;
  /** Число устройств в списке (`devices`): пустой список -- подсказка про установку. */
  onDevices: (count: number) => void;
  isAdMode: () => boolean;
}

export function createAdLogin(deps: AdLoginDeps): AdLogin {
  const q = <T>(selector: string): T => deps.root.querySelector(selector) as T;
  const pinPanel = q<El>("#pin-panel");
  const emptyHint = q<El>("#ad-empty");
  const loginPanel = q<El>("#ad-login");
  const form = q<El>("#ad-login-form");
  const userInput = q<InputEl>("#ad-login-user");
  const passwordInput = q<InputEl>("#ad-login-password");
  const submitBtn = q<ButtonEl>("#ad-login-submit");
  const statusEl = q<El>("#ad-login-status");
  const bar = q<El>("#ad-bar");
  const barName = q<El>("#ad-bar-name");
  const signOutBtn = q<ButtonEl>("#ad-sign-out-btn");

  let adMode = false;
  let signedIn = false;
  let pending = false;
  let deviceCount = 0;

  function render(): void {
    pinPanel.hidden = adMode;
    emptyHint.hidden = !(adMode && signedIn && deviceCount === 0);
    loginPanel.hidden = !(adMode && !signedIn);
    bar.hidden = !(adMode && signedIn);
    submitBtn.disabled = pending;
    userInput.disabled = pending;
    passwordInput.disabled = pending;
  }

  function setStatus(text: string): void {
    statusEl.textContent = text;
  }

  form.addEventListener("submit", (event) => {
    event.preventDefault();
    if (pending) return;
    const login = userInput.value.trim();
    const password = passwordInput.value;
    if (login === "" || password === "") {
      setStatus("Введите логин и пароль");
      return;
    }
    if (deps.isConnectionLost()) {
      setStatus("Нет связи с сервером — переподключаюсь…");
      return;
    }
    setStatus("");
    pending = true;
    render();
    deps.send({ type: "ad_login", login, password });
  });

  signOutBtn.addEventListener("click", () => deps.send({ type: "sign_out" }));

  return {
    onAuthenticated(msg) {
      adMode = msg.ad_login === true;
      signedIn = adMode && typeof msg.token === "string";
      pending = false;
      deviceCount = msg.devices.length;
      passwordInput.value = "";
      if (signedIn) {
        setStatus("");
        barName.textContent = adBarText(msg.ad_user);
      }
      render();
    },
    onError(message) {
      if (!pending) return false;
      pending = false;
      passwordInput.value = "";
      setStatus(adErrorLabel(message, deps.fallbackLabel));
      render();
      return true;
    },
    onSignedOut() {
      if (!adMode) return;
      signedIn = false;
      pending = false;
      passwordInput.value = "";
      setStatus(AD_SIGNED_OUT_NOTICE);
      render();
    },
    onDevices(count) {
      deviceCount = count;
      render();
    },
    onConnectionClosed() {
      pending = false;
      passwordInput.value = "";
      render();
    },
    isAdMode: () => adMode,
  };
}
