ARG BASE=runtime
FROM ${BASE}
COPY weights/ /weights/
COPY service/ /service/
ENTRYPOINT ["/bin/iris","/weights/model.json","/service/response.tmpl"]
