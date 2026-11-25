import assert from "node:assert";
import supertest from "supertest";
import cpeak, { Cpeak, parseForm } from "../lib/";

import type { CpeakRequest, CpeakResponse } from "../lib/types";

const PORT = 7543;
const request = supertest(`http://localhost:${PORT}`);

describe("Parsing request bodies with parseForm", function () {
  let server: Cpeak;

  before(function (done) {
    server = cpeak();

    server.beforeEach(parseForm({ limit: 100 }));

    server.route(
      "post",
      "/do-something",
      (req: CpeakRequest, res: CpeakResponse) => {
        res.status(200).json({ receivedData: req.body ?? null });
      }
    );

    server.handleErr((error: any, req: CpeakRequest, res: CpeakResponse) => {
      res.status(error.status).json({ code: error.code });
    });

    server.listen(PORT, done);
  });

  after(function (done) {
    server.close(done);
  });

  it("should turn a form body into an object", async function () {
    const form = { grant_type: "authorization_code", note: "a b & c=d ✓" };

    const res = await request.post("/do-something").type("form").send(form);

    assert.strictEqual(res.status, 200);
    assert.deepStrictEqual(res.body.receivedData, form);
  });

  it("should turn a field sent more than once into an array", async function () {
    const res = await request
      .post("/do-something")
      .type("form")
      .send("tag=a&tag=b&tag=c&name=Joe");

    assert.deepStrictEqual(res.body.receivedData, {
      tag: ["a", "b", "c"],
      name: "Joe"
    });
  });

  it("should leave bodies of other types alone", async function () {
    const res = await request.post("/do-something").send({ name: "Joe" });

    assert.strictEqual(res.status, 200);
    assert.strictEqual(res.body.receivedData, null);
  });

  it("should answer 413 to a body over the limit", async function () {
    const res = await request
      .post("/do-something")
      .type("form")
      .send(`note=${"x".repeat(200)}`);

    assert.strictEqual(res.status, 413);
    assert.strictEqual(res.body.code, "CPEAK_ERR_PAYLOAD_TOO_LARGE");
  });
});
