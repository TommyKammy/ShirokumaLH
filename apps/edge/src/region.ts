// Durable Objectsの配置のヒント（Cloudflareの地域の名前）と、場所から地域への対応（placement.ts。計画1A-03のステップ5）。
// Workersの外（テスト）でも使えるように、ほかのモジュールに依存しない。

/** Durable Objectsの配置のヒント（Cloudflareの地域の名前）。 */
const HINTS = new Set(["wnam", "enam", "sam", "weur", "eeur", "apac", "oc", "afr", "me"]);

export function hint(value: string | null | undefined): DurableObjectLocationHint | undefined {
  if (value === undefined || value === null || value === "") return undefined;
  if (!HINTS.has(value)) throw new Error(`unknown location hint: ${value}`);
  return value as DurableObjectLocationHint;
}

/** 北アメリカの西部の拠点（IATAコード）。ほかの北アメリカの拠点は東部（enam）とする。 */
const WEST_COLOS = new Set([
  "LAX", "SJC", "SFO", "SEA", "PDX", "LAS", "PHX", "SAN", "SMF", "SLC", "DEN", "ABQ", "BOI", "TUS", "HNL", "ANC",
  "YVR", "YYC", "YEG", "GDL", "TIJ", "HMO", "OAK", "FAT", "RNO",
]);

/** 国（ISO 3166-1 alpha-2）から地域へ。北アメリカ（US・CA・MX）は拠点で西部と東部に分ける。 */
const COUNTRY_REGIONS: Readonly<Record<string, DurableObjectLocationHint>> = (() => {
  const table: Record<string, DurableObjectLocationHint> = {};
  const put = (region: DurableObjectLocationHint, countries: string) => {
    for (const c of countries.split(" ")) table[c] = region;
  };
  put("enam", "US CA MX PR BS BM JM HT DO CU GT BZ HN SV NI CR PA TT BB");
  put("sam", "BR AR CL CO PE VE EC BO PY UY GY SR GF");
  put("weur", "GB IE FR BE NL LU DE AT CH LI IT ES PT AD MC SM VA MT DK NO SE FI IS FO GL IM JE GG GI");
  put("eeur", "PL CZ SK HU SI HR BA RS ME MK AL GR BG RO MD UA BY LT LV EE RU GE AM AZ CY TR XK");
  put("apac", "JP KR KP CN HK MO TW MN SG MY TH VN PH ID KH LA MM BN TL IN PK BD LK NP BT MV KZ UZ KG TJ TM AF");
  put("oc", "AU NZ FJ PG NC PF WS TO VU SB GU MP PW FM MH KI NR TV");
  put("afr", "ZA NG KE EG MA DZ TN LY GH CI SN ET TZ UG RW AO MZ ZM ZW BW NA MU MG CM CD CG GA SD SS SO DJ ER ML NE BF TD BJ TG LR SL GN GW GM MR CV ST GQ CF BI MW LS SZ RE YT SC KM");
  put("me", "AE SA QA KW BH OM YE IQ IR IL PS JO LB SY");
  return table;
})();

/**
 * Cloudflareの `/cdn-cgi/trace` の国（`loc`）と拠点（`colo`）から、Durable Objectsの配置のヒントへ。分からなければ
 * undefined（ヒントを付けない）。
 */
export function regionOf(loc: string | null, colo: string | null): DurableObjectLocationHint | undefined {
  if (loc === null) return undefined;
  const region = COUNTRY_REGIONS[loc.toUpperCase()];
  if (region === "enam" && colo !== null && WEST_COLOS.has(colo.toUpperCase())) return "wnam";
  return region;
}

