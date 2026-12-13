// 1文目の応答を受信してから、疑似端末での Ctrl+C または Ctrl+D の入力まで CLI に返さない。
const request = globalThis.fetch;
globalThis.fetch = async (path, init) => {
  const response = await request(path, init);
  if (path === process.env.SHIROKUMALH_URL + "/v1/sql" && response.ok) {
    globalThis.fetch = request;
    await new Promise((resolve) => {
      function onData(data) {
        if (!data.includes("\x03") && !data.includes("\x04")) return;
        process.stdin.off("data", onData);
        resolve();
      }
      process.stdin.on("data", onData);
      console.error("test: waiting for input");
    });
  }
  return response;
};
