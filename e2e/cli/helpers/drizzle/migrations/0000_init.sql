CREATE TABLE "authors" (
	"id" serial PRIMARY KEY,
	"name" text NOT NULL
);
--> statement-breakpoint
CREATE TABLE "posts" (
	"id" serial PRIMARY KEY,
	"author_id" integer NOT NULL REFERENCES "authors"("id") ON DELETE cascade,
	"title" text NOT NULL
);
--> statement-breakpoint
CREATE INDEX "posts_author_idx" ON "posts" ("author_id");
