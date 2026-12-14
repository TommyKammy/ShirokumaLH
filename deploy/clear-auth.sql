DELETE FROM oauthAccessToken;
DELETE FROM oauthRefreshToken;
DELETE FROM "session";
DELETE FROM verification;
DELETE FROM jwks;
DELETE FROM cli_device;
DELETE FROM cli_attempts;
UPDATE account SET accessToken=NULL, refreshToken=NULL, idToken=NULL,
 accessTokenExpiresAt=NULL, refreshTokenExpiresAt=NULL;
