export type GoogleCastMedia = {
  host: string;
  url: string;
  title?: string;
  contentType?: string;
  posterUrl?: string;
};

export async function castToGoogleDevice(
  media: GoogleCastMedia,
): Promise<string> {
  const { Client, DefaultMediaReceiver } = await import("castv2-client");

  return new Promise((resolve, reject) => {
    const client = new Client();
    let settled = false;

    // A connect that never answers must not hang forever: after 10 s the
    // client is closed and the cast fails instead of leaking a socket.
    const timeout = setTimeout(() => {
      if (settled) return;
      settled = true;
      try {
        client.close();
      } catch {
        // Already closed.
      }
      reject(new Error("Google Cast connection timed out after 10 seconds"));
    }, 10_000);
    const settle = (finish: () => void): void => {
      if (settled) return;
      settled = true;
      clearTimeout(timeout);
      finish();
    };

    client.connect(media.host, () => {
      client.launch(DefaultMediaReceiver, (err: Error | null, player: any) => {
        if (err) {
          client.close();
          settle(() => reject(err));
          return;
        }

        player.load(
          {
            contentId: media.url,
            contentType: media.contentType || "video/mp4",
            streamType: "BUFFERED",
            metadata: {
              type: 0,
              metadataType: 0,
              title: media.title || "CinaVault 3.0",
              images: media.posterUrl ? [{ url: media.posterUrl }] : [],
            },
          },
          { autoplay: true },
          (loadErr: Error | null) => {
            client.close();
            if (loadErr) settle(() => reject(loadErr));
            else settle(() => resolve("Casting started"));
          },
        );
      });
    });

    client.on("error", (err: Error) => {
      client.close();
      settle(() => reject(err));
    });
  });
}
