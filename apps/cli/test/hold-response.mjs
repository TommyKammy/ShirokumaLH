// 1文目の応答を受信してから、疑似端末での Ctrl+C 入力まで CLI に返さない。
const request = globalThis.fetch;
globalThis.fetch = async (path, init) => {
  const response = await request(path, init);
  if (path === process.env.SHIROKUMALH_URL + "/v1/sql" && response.ok) {
    globalThis.fetch = request;
    await new Promise((resolve) => {
      process.stdin.once("data", resolve);
      console.error("test: waiting for interrupt");
    });
  }
  return response;
};
