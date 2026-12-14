FROM node:24-alpine
WORKDIR /srv
COPY apps/ apps/
COPY --chmod=755 shirokuma-server /usr/local/bin/
RUN mkdir /state && chown node:node /state
USER node
CMD ["node", "apps/edge/dist/node-server.mjs"]
