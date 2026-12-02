import { render, waitFor } from "@testing-library/react";
import { renderAsync } from "docx-preview";
import { expect, it, vi } from "vitest";
import { DocxPreview } from "./DocxPreview";

vi.mock("docx-preview", () => ({ renderAsync: vi.fn(async () => undefined) }));

it("disables embedded HTML subdocuments in DOCX previews", async () => {
  render(<DocxPreview data={new Uint8Array()} t={(key) => key} onCorrupt={vi.fn()} />);

  await waitFor(() => {
    expect(renderAsync).toHaveBeenCalledWith(
      expect.any(Blob),
      expect.any(HTMLElement),
      expect.any(HTMLElement),
      expect.objectContaining({ renderAltChunks: false }),
    );
  });
});
