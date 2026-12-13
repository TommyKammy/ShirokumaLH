// 実際の CLI プロセス内で、指定した書き込みの確定応答だけを受信後に破棄する。
// コミット前の失敗や別の文の失敗では、この試験の成功条件を満たさない。
const request = globalThis.fetch;
globalThis.fetch = async (path, init) => {
  const response = await request(path, init);
  if (path === process.env.SHIROKUMALH_URL + "/v1/sql" && response.ok &&
      response.headers.get("x-shirokuma-operation-id") === process.env.LOST_OPERATION) {
    await response.arrayBuffer();
    console.error("test: lost committed response");
    throw new Error("response lost");
  }
  return response;
};
