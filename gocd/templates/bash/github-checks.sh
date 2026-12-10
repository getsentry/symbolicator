#!/bin/bash

checks-githubactions-checkruns2 \
  getsentry/symbolicator \
  ${GO_REVISION_SYMBOLICATOR_REPO} \
  'Required checks' \
  'Assemble' \
  'Upload gocd artifacts'
