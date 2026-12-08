// バッチ境界とページ境界は一致しない。各ページにスキーマと終端を含め、単独で読めるIPCにする。
import { RecordBatchReader, type RecordBatch, Table, tableToIPC } from "apache-arrow";

export async function* resultPages(response: Response, pageRows: number): AsyncGenerator<Uint8Array> {
  if (!Number.isSafeInteger(pageRows) || pageRows <= 0) throw new RangeError("pageRows must be a positive integer");
  const reader = await RecordBatchReader.from(response);
  try {
    await reader.open();
    const schema = reader.schema;
    let batches: RecordBatch[] = [];
    let count = 0;
    let emitted = false;
    for await (const batch of reader) {
      for (let start = 0; start < batch.numRows;) {
        const take = Math.min(pageRows - count, batch.numRows - start);
        batches.push(batch.slice(start, start + take));
        count += take;
        start += take;
        if (count === pageRows) {
          yield tableToIPC(new Table(schema, batches));
          emitted = true;
          batches = [];
          count = 0;
        }
      }
    }
    if (count > 0 || !emitted) yield tableToIPC(new Table(schema, batches));
  } finally {
    await reader.cancel();
  }
}

/** 未公開の途中結果にはページ番号を割り当てない。最後に目録が保存されてからだけ公開する。 */
export async function writePages(
  response: Response,
  pageRows: number,
  putPage: (index: number, bytes: Uint8Array) => Promise<void>,
): Promise<{ first: Uint8Array; count: number }> {
  let count = 0;
  let first: Uint8Array | undefined;
  for await (const bytes of resultPages(response, pageRows)) {
    first ??= bytes;
    await putPage(count++, bytes);
  }
  if (!first) throw new Error("The Arrow response did not contain a schema.");
  return { first, count };
}
