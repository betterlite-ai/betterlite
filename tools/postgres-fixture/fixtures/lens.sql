CREATE TABLE "LiteLLM_Lens" (
    "id" TEXT NOT NULL PRIMARY KEY,
    "version" INTEGER NOT NULL DEFAULT 0,
    "data" JSONB NOT NULL
);
CREATE TABLE "LiteLLM_LensWorker" (
    "id" TEXT NOT NULL PRIMARY KEY,
    "token_hash" TEXT NOT NULL UNIQUE,
    "data" JSONB NOT NULL
);
CREATE TABLE "LiteLLM_LensRun" (
    "id" TEXT NOT NULL PRIMARY KEY,
    "lens_id" TEXT NOT NULL,
    "created_at" TIMESTAMP(3) NOT NULL,
    "data" JSONB NOT NULL
);
CREATE INDEX "LiteLLM_LensRun_lens_id_created_at_idx" ON "LiteLLM_LensRun"("lens_id", "created_at");
