import { en, type Messages } from "./en";
import { ja } from "./ja";

export type Locale = "en" | "ja";
export type LanguagePreference = "system" | Locale;

export const catalogs: Record<Locale, Messages> = { en, ja };
export type { Messages };

export function resolveLocale(preference: unknown, fallback: Locale = "en"): Locale {
  return preference === "en" || preference === "ja" ? preference : fallback;
}
