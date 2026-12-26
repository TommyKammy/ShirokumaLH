export const ISOLATED_LAKEKEEPER_ORIGIN: string;
export const ISOLATED_CATALOG_URI: string;
export const ISOLATED_S3_ENDPOINT: string;

export function sha256Hex(data: string | Uint8Array): string;
export function makeWarehouseName(
  target: "native" | "workers",
  role: string,
  salt?: string,
): string;
export function reportFailed(report: {
  failures?: readonly unknown[];
  gaps?: readonly unknown[];
}): boolean;
export function stageKeyFromUploadUrl(uploadUrl: string, bucket: string): string;
export function assertCatalogMapping(
  mapping: unknown,
  targetBucket: string,
): {
  bucket: string;
  tables: Record<string, string>;
  uuids: Record<string, string>;
};
